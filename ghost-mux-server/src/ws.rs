//! Minimal RFC 6455 server side over a blocking `TcpStream`.
//!
//! A connection is read on one thread and written on another, so input never
//! waits behind output (or a poll timer). Every frame is written whole under one
//! lock, which keeps control replies (pong, close) from interleaving with data.

use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Largest client message accepted (a big paste fits comfortably).
const MAX_MESSAGE_BYTES: usize = 16 * 1024 * 1024;
/// A client that can't take a frame for this long is treated as gone.
const WRITE_TIMEOUT: Duration = Duration::from_secs(20);

const OP_CONTINUATION: u8 = 0x0;
const OP_TEXT: u8 = 0x1;
const OP_BINARY: u8 = 0x2;
const OP_CLOSE: u8 = 0x8;
const OP_PING: u8 = 0x9;
const OP_PONG: u8 = 0xA;

pub enum Incoming {
    Text(String),
    Binary(Vec<u8>),
    Close,
}

/// The write half, shared by the threads serving one connection.
pub struct WsConn {
    out: Mutex<TcpStream>,
    closed: AtomicBool,
}

/// The read half, owned by the connection's reader thread.
pub struct WsReader {
    stream: TcpStream,
    pending: Vec<u8>,
    conn: Arc<WsConn>,
}

/// Completes the handshake for a request whose headers were already read.
/// `leftover` is anything the caller buffered past the headers.
pub fn accept(stream: TcpStream, key: &str, leftover: Vec<u8>) -> io::Result<(Arc<WsConn>, WsReader)> {
    let _ = stream.set_nodelay(true);
    stream.set_read_timeout(None)?;
    stream.set_write_timeout(Some(WRITE_TIMEOUT))?;
    let accept_key = tungstenite::handshake::derive_accept_key(key.trim().as_bytes());
    let response = format!(
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n\r\n",
        accept_key
    );
    let mut writer = stream.try_clone()?;
    writer.write_all(response.as_bytes())?;
    writer.flush()?;
    let conn = Arc::new(WsConn {
        out: Mutex::new(writer),
        closed: AtomicBool::new(false),
    });
    let reader = WsReader {
        stream,
        pending: leftover,
        conn: conn.clone(),
    };
    Ok((conn, reader))
}

impl WsConn {
    pub fn send_text(&self, text: &str) -> io::Result<()> {
        self.write_frame(OP_TEXT, text.as_bytes())
    }

    pub fn send_binary(&self, data: &[u8]) -> io::Result<()> {
        self.write_frame(OP_BINARY, data)
    }

    /// Sends a close frame (best effort) and stops the connection.
    pub fn close(&self, code: u16, reason: &str) {
        if !self.closed.load(Ordering::SeqCst) {
            let mut payload = code.to_be_bytes().to_vec();
            payload.extend_from_slice(&reason.as_bytes()[..reason.len().min(120)]);
            let _ = self.write_frame(OP_CLOSE, &payload);
        }
        self.shutdown();
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    /// Marks the connection closed and unblocks both halves.
    pub fn shutdown(&self) {
        self.closed.store(true, Ordering::SeqCst);
        if let Ok(out) = self.out.lock() {
            let _ = out.shutdown(Shutdown::Both);
        }
    }

    fn write_frame(&self, opcode: u8, payload: &[u8]) -> io::Result<()> {
        if self.is_closed() {
            return Err(io::Error::new(io::ErrorKind::NotConnected, "websocket closed"));
        }
        let mut frame = Vec::with_capacity(payload.len() + 10);
        frame.push(0x80 | opcode);
        let len = payload.len();
        if len < 126 {
            frame.push(len as u8);
        } else if len <= u16::MAX as usize {
            frame.push(126);
            frame.extend_from_slice(&(len as u16).to_be_bytes());
        } else {
            frame.push(127);
            frame.extend_from_slice(&(len as u64).to_be_bytes());
        }
        frame.extend_from_slice(payload);
        let mut out = self.out.lock().map_err(|_| io::Error::other("websocket lock poisoned"))?;
        let result = out.write_all(&frame).and_then(|_| out.flush());
        if result.is_err() {
            self.closed.store(true, Ordering::SeqCst);
            let _ = out.shutdown(Shutdown::Both);
        }
        result
    }
}

impl WsReader {
    /// Blocks until the next data message. Pings are answered here; a close
    /// frame, EOF or protocol error ends the connection.
    pub fn next(&mut self) -> io::Result<Incoming> {
        let mut message: Vec<u8> = Vec::new();
        let mut message_op: Option<u8> = None;
        loop {
            let (fin, opcode, payload) = match self.read_frame() {
                Ok(frame) => frame,
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(Incoming::Close),
                Err(e) => return Err(e),
            };
            match opcode {
                OP_CLOSE => {
                    let code = if payload.len() >= 2 { [payload[0], payload[1]] } else { 1000u16.to_be_bytes() };
                    let _ = self.conn.write_frame(OP_CLOSE, &code);
                    self.conn.shutdown();
                    return Ok(Incoming::Close);
                }
                OP_PING => {
                    let _ = self.conn.write_frame(OP_PONG, &payload);
                }
                OP_PONG => {}
                OP_TEXT | OP_BINARY | OP_CONTINUATION => {
                    if opcode == OP_CONTINUATION {
                        if message_op.is_none() {
                            return Err(protocol_error("continuation without a message"));
                        }
                    } else {
                        if message_op.is_some() {
                            return Err(protocol_error("new message inside a fragmented one"));
                        }
                        message_op = Some(opcode);
                    }
                    if message.len() + payload.len() > MAX_MESSAGE_BYTES {
                        return Err(protocol_error("message too large"));
                    }
                    message.extend_from_slice(&payload);
                    if fin {
                        let data = std::mem::take(&mut message);
                        return Ok(match message_op {
                            Some(OP_TEXT) => Incoming::Text(String::from_utf8_lossy(&data).into_owned()),
                            _ => Incoming::Binary(data),
                        });
                    }
                }
                _ => return Err(protocol_error("unknown opcode")),
            }
        }
    }

    fn read_frame(&mut self) -> io::Result<(bool, u8, Vec<u8>)> {
        let mut head = [0u8; 2];
        self.read_exact(&mut head)?;
        let fin = head[0] & 0x80 != 0;
        let opcode = head[0] & 0x0f;
        let masked = head[1] & 0x80 != 0;
        let mut len = (head[1] & 0x7f) as u64;
        if len == 126 {
            let mut ext = [0u8; 2];
            self.read_exact(&mut ext)?;
            len = u16::from_be_bytes(ext) as u64;
        } else if len == 127 {
            let mut ext = [0u8; 8];
            self.read_exact(&mut ext)?;
            len = u64::from_be_bytes(ext);
        }
        if len > MAX_MESSAGE_BYTES as u64 {
            return Err(protocol_error("frame too large"));
        }
        let mut mask = [0u8; 4];
        if masked {
            self.read_exact(&mut mask)?;
        }
        let mut payload = vec![0u8; len as usize];
        self.read_exact(&mut payload)?;
        if masked {
            for (i, byte) in payload.iter_mut().enumerate() {
                *byte ^= mask[i % 4];
            }
        }
        Ok((fin, opcode, payload))
    }

    fn read_exact(&mut self, buf: &mut [u8]) -> io::Result<()> {
        let from_pending = buf.len().min(self.pending.len());
        if from_pending > 0 {
            buf[..from_pending].copy_from_slice(&self.pending[..from_pending]);
            self.pending.drain(..from_pending);
        }
        self.stream.read_exact(&mut buf[from_pending..])
    }
}

fn protocol_error(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.to_string())
}
