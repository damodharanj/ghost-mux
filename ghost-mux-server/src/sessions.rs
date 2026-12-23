//! Server-owned terminal sessions.
//!
//! Each session keeps its recent output in a scrollback ring addressed by absolute
//! byte offsets. Reading never consumes it: every viewer (web tab, desktop poller)
//! keeps its own offset, so all of them see the same stream, and a viewer that
//! reconnects resumes exactly where it left off.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io::{self, Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use portable_pty::{native_pty_system, CommandBuilder, MasterPty, PtySize};
use serde_json::{json, Value};

use crate::shell_process::ShellProcess;
use crate::ws::{Incoming, WsConn, WsReader};

/// Output kept per session for replay and scrollback.
pub const SCROLLBACK_BYTES: usize = 2 * 1024 * 1024;
/// Most output replayed to a viewer that opens a session or comes back far behind.
/// Agents redraw constantly, so the full scrollback is mostly stale frames, and
/// parsing it all makes a phone's browser unusable.
pub const REPLAY_BYTES: usize = 128 * 1024;
/// Trim in batches rather than on every read.
const TRIM_SLACK: usize = 256 * 1024;
/// How far past the cut to look for a line start, so a replay rarely begins
/// in the middle of an escape sequence.
const LINE_ALIGN_WINDOW: usize = 8 * 1024;
/// Largest output frame sent to a viewer at once.
const MAX_FRAME_BYTES: usize = 64 * 1024;
/// Idle connections get a heartbeat this often, so either side notices a dead link.
pub const HEARTBEAT: Duration = Duration::from_secs(15);
/// Size owner for sizes set through the `pty.resize` RPC (the desktop app).
pub const RPC_CLIENT: u64 = 0;

/// WebSocket close codes the web client acts on.
pub const CLOSE_EXITED: u16 = 4000;
pub const CLOSE_NOT_FOUND: u16 = 4404;
pub const CLOSE_TERMINATED: u16 = 4410;
pub const CLOSE_UNAUTHORIZED: u16 = 4401;

// --- DEC private mode tracking ---------------------------------------------

/// DEC private modes that a fresh terminal needs in order to show and drive a
/// running program correctly: screen buffer, cursor keys, mouse, paste, focus.
const TRACKED_MODES: &[u16] = &[1, 7, 25, 47, 1047, 1049, 1000, 1002, 1003, 1004, 1005, 1006, 1015, 2004];

fn mode_default(mode: u16) -> bool {
    matches!(mode, 7 | 25)
}

fn is_screen_mode(mode: u16) -> bool {
    matches!(mode, 47 | 1047 | 1049)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Scan {
    Ground,
    Esc,
    Csi,
    Private,
}

/// Follows `ESC [ ? Pm h|l` sequences across chunk boundaries.
#[derive(Clone, Debug)]
pub struct ModeTracker {
    scan: Scan,
    params: Vec<u8>,
    modes: BTreeMap<u16, bool>,
}

impl ModeTracker {
    pub fn new() -> Self {
        Self {
            scan: Scan::Ground,
            params: Vec::new(),
            modes: BTreeMap::new(),
        }
    }

    #[cfg(test)]
    pub fn feed(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.feed_byte(byte);
        }
    }

    fn feed_byte(&mut self, byte: u8) {
        self.scan = match (self.scan, byte) {
            (_, 0x1b) => Scan::Esc,
            (Scan::Ground, _) => Scan::Ground,
            (Scan::Esc, b'[') => Scan::Csi,
            (Scan::Esc, b'c') => {
                // RIS: full reset.
                self.modes.clear();
                Scan::Ground
            }
            (Scan::Esc, _) => Scan::Ground,
            (Scan::Csi, b'?') => {
                self.params.clear();
                Scan::Private
            }
            (Scan::Csi, _) => Scan::Ground,
            (Scan::Private, b'0'..=b'9' | b';') if self.params.len() < 64 => {
                self.params.push(byte);
                Scan::Private
            }
            (Scan::Private, b'h' | b'l') => {
                self.apply(byte == b'h');
                Scan::Ground
            }
            (Scan::Private, _) => Scan::Ground,
        };
    }

    fn apply(&mut self, on: bool) {
        for part in self.params.split(|&c| c == b';') {
            let Some(mode) = std::str::from_utf8(part).ok().and_then(|s| s.parse::<u16>().ok()) else {
                continue;
            };
            if !TRACKED_MODES.contains(&mode) {
                continue;
            }
            if on == mode_default(mode) {
                self.modes.remove(&mode);
            } else {
                self.modes.insert(mode, on);
            }
        }
    }

    /// Escape sequences that put a fresh terminal into the tracked state.
    pub fn prelude(&self) -> String {
        let mut ordered: Vec<(u16, bool)> = self.modes.iter().map(|(m, on)| (*m, *on)).collect();
        // Switch screen buffers first; the other modes apply to whichever is active.
        ordered.sort_by_key(|(mode, _)| !is_screen_mode(*mode));
        ordered
            .into_iter()
            .map(|(mode, on)| format!("\x1b[?{}{}", mode, if on { 'h' } else { 'l' }))
            .collect()
    }
}

// --- Scrollback ring ---------------------------------------------------------

pub struct Scrollback {
    buf: VecDeque<u8>,
    /// Absolute offset of `buf[0]`.
    start: u64,
    /// Modes as of `start`: the bytes trimmed so far pass through it.
    head_modes: ModeTracker,
    capacity: usize,
    slack: usize,
}

impl Scrollback {
    pub fn new(capacity: usize, slack: usize) -> Self {
        Self {
            buf: VecDeque::new(),
            start: 0,
            head_modes: ModeTracker::new(),
            capacity,
            slack,
        }
    }

    pub fn start(&self) -> u64 {
        self.start
    }

    pub fn end(&self) -> u64 {
        self.start + self.buf.len() as u64
    }

    pub fn push(&mut self, bytes: &[u8]) {
        self.buf.extend(bytes);
        if self.buf.len() > self.capacity + self.slack {
            self.trim();
        }
    }

    fn trim(&mut self) {
        let cut = self.clean_cut(self.buf.len() - self.capacity);
        for byte in self.buf.drain(..cut) {
            self.head_modes.feed_byte(byte);
        }
        self.start += cut as u64;
    }

    /// Moves index `cut` forward to a line start if one is near, and never leaves
    /// it inside a UTF-8 sequence.
    fn clean_cut(&self, mut cut: usize) -> usize {
        let len = self.buf.len();
        let window_end = (cut + LINE_ALIGN_WINDOW).min(len);
        if let Some(pos) = self.buf.range(cut..window_end).position(|&b| b == b'\n') {
            cut += pos + 1;
        }
        while cut < len && self.buf[cut] & 0xC0 == 0x80 {
            cut += 1;
        }
        cut
    }

    /// Where to start a viewer that needs a fresh replay of at most `max` bytes:
    /// the offset, and the escape sequences that recreate the modes in effect there.
    pub fn replay_start(&self, max: usize) -> (u64, String) {
        if self.buf.len() <= max {
            return (self.start, self.head_modes.prelude());
        }
        let cut = self.clean_cut(self.buf.len() - max);
        let mut modes = self.head_modes.clone();
        for &byte in self.buf.range(..cut) {
            modes.feed_byte(byte);
        }
        (self.start + cut as u64, modes.prelude())
    }

    /// Up to `max` bytes from absolute offset `from`, clamped to what is kept.
    pub fn read_from(&self, from: u64, max: usize) -> Vec<u8> {
        let from = from.clamp(self.start, self.end());
        let idx = (from - self.start) as usize;
        let end = idx.saturating_add(max).min(self.buf.len());
        self.buf.range(idx..end).copied().collect()
    }

    /// Escape sequences that recreate the modes in effect at `start`.
    #[cfg(test)]
    pub fn prelude(&self) -> String {
        self.head_modes.prelude()
    }
}

/// Length of the longest prefix that doesn't end inside a UTF-8 sequence.
pub fn utf8_safe_len(bytes: &[u8]) -> usize {
    let len = bytes.len();
    for back in 1..=len.min(3) {
        let byte = bytes[len - back];
        if byte & 0xC0 == 0x80 {
            continue;
        }
        let needed = match byte {
            0xF0..=0xFF => 4,
            0xE0..=0xEF => 3,
            0xC0..=0xDF => 2,
            _ => 1,
        };
        return if needed > back { len - back } else { len };
    }
    len
}

// --- Change notification across sessions ----------------------------------

/// Version counter for anything shown in the session list; `/events` viewers
/// wait on it.
pub struct EventBus {
    version: Mutex<u64>,
    changed: Condvar,
    /// Recent notifications, oldest first, each with an increasing id.
    notes: Mutex<VecDeque<(u64, Value)>>,
}

/// Notifications kept for `/events` viewers that are momentarily behind.
const NOTES_KEPT: usize = 50;

impl EventBus {
    pub fn new() -> Self {
        Self {
            version: Mutex::new(0),
            changed: Condvar::new(),
            notes: Mutex::new(VecDeque::new()),
        }
    }

    /// Adds a notification (its `id` is filled in) and wakes `/events` viewers.
    pub fn push_note(&self, mut note: Value) -> Value {
        {
            let mut notes = self.notes.lock().unwrap_or_else(|e| e.into_inner());
            let id = notes.back().map(|(id, _)| id + 1).unwrap_or(1);
            note["id"] = json!(id);
            notes.push_back((id, note.clone()));
            while notes.len() > NOTES_KEPT {
                notes.pop_front();
            }
        }
        self.bump();
        note
    }

    /// Id of the newest notification (0 if none yet).
    pub fn last_note_id(&self) -> u64 {
        self.notes.lock().unwrap_or_else(|e| e.into_inner()).back().map(|(id, _)| *id).unwrap_or(0)
    }

    /// Notifications newer than `after`.
    pub fn notes_after(&self, after: u64) -> Vec<Value> {
        let notes = self.notes.lock().unwrap_or_else(|e| e.into_inner());
        notes.iter().filter(|(id, _)| *id > after).map(|(_, n)| n.clone()).collect()
    }

    pub fn bump(&self) {
        let mut version = self.version.lock().unwrap_or_else(|e| e.into_inner());
        *version += 1;
        self.changed.notify_all();
    }

    pub fn version(&self) -> u64 {
        *self.version.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Wakes waiters without a change, so they can re-check `stop`.
    pub fn wake(&self) {
        let _guard = self.version.lock().unwrap_or_else(|e| e.into_inner());
        self.changed.notify_all();
    }

    /// Waits until the version moves past `seen`, `stop` returns true, or the timeout passes.
    pub fn wait_for_change(&self, seen: u64, timeout: Duration, stop: impl Fn() -> bool) -> u64 {
        let guard = self.version.lock().unwrap_or_else(|e| e.into_inner());
        let (guard, _) = self
            .changed
            .wait_timeout_while(guard, timeout, |version| *version == seen && !stop())
            .unwrap_or_else(|e| e.into_inner());
        *guard
    }
}

// --- Sessions ----------------------------------------------------------------

#[derive(Clone)]
struct Meta {
    cols: u16,
    rows: u16,
    running_agent: Option<String>,
    last_event: Option<String>,
}

/// What an agent lifecycle event means for the person watching.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Attention {
    /// The agent finished its turn.
    Finished,
    /// The agent is waiting for an answer or an approval.
    NeedsInput,
}

impl Attention {
    pub fn as_str(self) -> &'static str {
        match self {
            Attention::Finished => "finished",
            Attention::NeedsInput => "needs_input",
        }
    }
}

/// Repeated "needs input" alerts within this window are dropped.
const ATTENTION_DEBOUNCE: Duration = Duration::from_secs(3);

struct SessionState {
    scrollback: Scrollback,
    /// Shared position of `pty.read` callers that pass no `since`.
    legacy_cursor: u64,
    meta: Meta,
    meta_version: u64,
    exited: bool,
    terminated: bool,
    /// WebSocket viewers and the size each one would fit.
    viewers: HashMap<u64, Option<(u16, u16)>>,
    /// Some viewer has been attached before, so terminal queries in the kept
    /// output were already answered.
    viewed: bool,
    /// Whose size the PTY has; the viewer that last typed or focused wins.
    size_owner: Option<u64>,
    /// An agent is working on a turn (between Start and Stop).
    agent_busy: bool,
    last_attention: Option<(Attention, Instant)>,
}

pub struct SpawnOptions {
    pub id: String,
    pub seq: u64,
    pub cmd: CommandBuilder,
    pub cols: u16,
    pub rows: u16,
    pub cwd: String,
    pub hook_token: String,
}

pub struct PtySession {
    pub id: String,
    pub cwd: String,
    /// Secret part of this session's hook URL, so only programs running in it
    /// (which see it in `GHOST_MUX_HOOK_URL`) can report agent events.
    pub hook_token: String,
    seq: u64,
    created_at: u64,
    state: Mutex<SessionState>,
    changed: Condvar,
    input: Mutex<mpsc::Sender<Vec<u8>>>,
    master: Mutex<Box<dyn MasterPty + Send>>,
    #[cfg_attr(not(unix), allow(dead_code))]
    shell: ShellProcess,
    hung_up: AtomicBool,
    bus: Arc<EventBus>,
}

impl PtySession {
    pub fn spawn(opts: SpawnOptions, bus: Arc<EventBus>) -> Result<Arc<Self>, String> {
        let cols = opts.cols.max(2);
        let rows = opts.rows.max(1);
        let pair = native_pty_system()
            .openpty(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|e| e.to_string())?;
        let child = pair.slave.spawn_command(opts.cmd).map_err(|e| e.to_string())?;
        let shell = ShellProcess::new(child);
        drop(pair.slave);

        let mut writer = pair.master.take_writer().map_err(|e| e.to_string())?;
        let mut reader = pair.master.try_clone_reader().map_err(|e| e.to_string())?;
        let (input_tx, input_rx) = mpsc::channel::<Vec<u8>>();

        let session = Arc::new(PtySession {
            id: opts.id,
            cwd: opts.cwd,
            hook_token: opts.hook_token,
            seq: opts.seq,
            created_at: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0),
            state: Mutex::new(SessionState {
                scrollback: Scrollback::new(SCROLLBACK_BYTES, TRIM_SLACK),
                legacy_cursor: 0,
                meta: Meta {
                    cols,
                    rows,
                    running_agent: None,
                    last_event: None,
                },
                meta_version: 0,
                exited: false,
                terminated: false,
                viewers: HashMap::new(),
                viewed: false,
                size_owner: None,
                agent_busy: false,
                last_attention: None,
            }),
            changed: Condvar::new(),
            input: Mutex::new(input_tx),
            master: Mutex::new(pair.master),
            shell,
            hung_up: AtomicBool::new(false),
            bus,
        });

        // One writer thread per session: a program that stops reading its input
        // blocks only its own queue, never a viewer's connection.
        thread::spawn(move || {
            for chunk in input_rx {
                if writer.write_all(&chunk).and_then(|_| writer.flush()).is_err() {
                    break;
                }
            }
        });

        // The reader holds only a weak reference, so dropping the session (and
        // hanging up the shell) isn't held back by a read that never returns.
        let weak = Arc::downgrade(&session);
        thread::spawn(move || {
            let mut buf = vec![0u8; 16 * 1024];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => match weak.upgrade() {
                        Some(session) => session.push_output(&buf[..n]),
                        None => return,
                    },
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
            if let Some(session) = weak.upgrade() {
                session.mark_exited();
            }
        });

        Ok(session)
    }

    fn lock(&self) -> MutexGuard<'_, SessionState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn seq(&self) -> u64 {
        self.seq
    }

    /// The program in it has exited.
    pub fn is_exited(&self) -> bool {
        self.lock().exited
    }

    /// An agent in it is working on a turn (between its Start and Stop hooks).
    pub fn agent_busy(&self) -> bool {
        self.lock().agent_busy
    }

    /// Waits up to `timeout` for the program to exit; true if it did.
    pub fn wait_exited(&self, timeout: Duration) -> bool {
        let st = self.lock();
        let (st, _) = self
            .changed
            .wait_timeout_while(st, timeout, |st| !st.exited)
            .unwrap_or_else(|e| e.into_inner());
        st.exited
    }

    fn push_output(&self, bytes: &[u8]) {
        self.lock().scrollback.push(bytes);
        self.changed.notify_all();
    }

    fn mark_exited(&self) {
        self.lock().exited = true;
        self.changed.notify_all();
        self.bus.bump();
    }

    /// Wakes this session's viewers so they re-check their connection.
    fn wake(&self) {
        let _guard = self.lock();
        self.changed.notify_all();
    }

    pub fn write_input(&self, bytes: Vec<u8>) -> Result<(), String> {
        if bytes.is_empty() {
            return Ok(());
        }
        self.input
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .send(bytes)
            .map_err(|_| "Terminal input is closed".to_string())
    }

    /// Records an agent lifecycle event (already normalized: Ready, Start, Stop or
    /// PermissionRequest) and says whether it deserves the user's attention.
    pub fn set_agent_event(&self, event: &str) -> Option<Attention> {
        let mut st = self.lock();
        st.meta.last_event = Some(event.to_string());
        let attention = match event {
            "Ready" => {
                st.meta.running_agent = Some("ActiveAgent".to_string());
                st.agent_busy = false;
                None
            }
            "Start" => {
                st.meta.running_agent = Some("ActiveAgent".to_string());
                st.agent_busy = true;
                None
            }
            "Stop" => {
                st.meta.running_agent = None;
                // A session that ends right after a finished turn is not news.
                std::mem::replace(&mut st.agent_busy, false).then_some(Attention::Finished)
            }
            "PermissionRequest" => Some(Attention::NeedsInput),
            _ => None,
        };
        // Agents can ask again in quick succession (one hook per tool call);
        // "finished" is already limited to once per turn by `agent_busy`.
        let attention = attention.filter(|kind| {
            let repeat = *kind == Attention::NeedsInput
                && matches!(st.last_attention, Some((last, at)) if last == *kind && at.elapsed() < ATTENTION_DEBOUNCE);
            !repeat
        });
        if let Some(kind) = attention {
            st.last_attention = Some((kind, Instant::now()));
        }
        st.meta_version += 1;
        drop(st);
        self.changed.notify_all();
        self.bus.bump();
        attention
    }

    /// Name of the program in the foreground of this terminal (e.g. "claude"),
    /// unless it is just the shell.
    pub fn foreground_program(&self) -> Option<String> {
        #[cfg(unix)]
        {
            let pid = self.master.lock().ok()?.process_group_leader()?;
            let out = std::process::Command::new("ps").args(["-o", "comm=", "-p", &pid.to_string()]).output().ok()?;
            let name = String::from_utf8_lossy(&out.stdout).trim().to_string();
            let name = name.rsplit('/').next().unwrap_or("").trim_start_matches('-').to_string();
            let shells = ["sh", "bash", "zsh", "fish", "dash", "ksh", "tcsh", "csh", "nu", "login"];
            (!name.is_empty() && !shells.contains(&name.as_str())).then_some(name)
        }
        #[cfg(not(unix))]
        {
            None
        }
    }

    pub fn resize_from_rpc(&self, cols: u16, rows: u16) -> Result<(), String> {
        let mut st = self.lock();
        st.size_owner = Some(RPC_CLIENT);
        self.apply_size(&mut st, cols, rows)
    }

    fn set_viewer_size(&self, viewer: u64, cols: u16, rows: u16, claim: bool) {
        let mut st = self.lock();
        match st.viewers.get_mut(&viewer) {
            Some(slot) => *slot = Some((cols, rows)),
            None => return,
        }
        let owner_present = match st.size_owner {
            Some(RPC_CLIENT) => true,
            Some(owner) => st.viewers.contains_key(&owner),
            None => false,
        };
        if claim || st.size_owner == Some(viewer) || !owner_present {
            st.size_owner = Some(viewer);
            let _ = self.apply_size(&mut st, cols, rows);
        }
    }

    fn claim_size(&self, viewer: u64) {
        let mut st = self.lock();
        if st.size_owner == Some(viewer) {
            return;
        }
        if let Some(Some((cols, rows))) = st.viewers.get(&viewer).copied() {
            st.size_owner = Some(viewer);
            let _ = self.apply_size(&mut st, cols, rows);
        }
    }

    fn apply_size(&self, st: &mut SessionState, cols: u16, rows: u16) -> Result<(), String> {
        let cols = cols.clamp(2, 1000);
        let rows = rows.clamp(1, 500);
        if st.meta.cols == cols && st.meta.rows == rows {
            return Ok(());
        }
        self.master
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .resize(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|e| e.to_string())?;
        st.meta.cols = cols;
        st.meta.rows = rows;
        st.meta_version += 1;
        self.changed.notify_all();
        self.bus.bump();
        Ok(())
    }

    /// Returns whether the session had a viewer before this one.
    fn attach_viewer(&self, viewer: u64) -> bool {
        let mut st = self.lock();
        st.viewers.insert(viewer, None);
        let viewed = std::mem::replace(&mut st.viewed, true);
        drop(st);
        self.bus.bump();
        viewed
    }

    fn detach_viewer(&self, viewer: u64) {
        let mut st = self.lock();
        st.viewers.remove(&viewer);
        if st.size_owner == Some(viewer) {
            st.size_owner = None;
        }
        drop(st);
        self.bus.bump();
    }

    /// Ends the session: viewers are told, and the shell is hung up.
    pub fn terminate(&self) {
        self.lock().terminated = true;
        self.changed.notify_all();
        self.hang_up();
    }

    fn hang_up(&self) {
        if self.hung_up.swap(true, Ordering::SeqCst) {
            return;
        }
        // The reader thread holds its own PTY handle, so dropping ours doesn't
        // hang up the terminal; the processes have to be signalled explicitly.
        #[cfg(unix)]
        {
            let foreground = self
                .master
                .lock()
                .ok()
                .and_then(|master| master.process_group_leader());
            self.shell.hang_up(foreground);
        }
    }

    /// `pty.read`. With `since`, returns output from that offset. Without it,
    /// continues from a cursor shared by such callers (the desktop app's poller),
    /// which keeps the old drain-style API working without taking output away
    /// from anyone else.
    pub fn read_rpc(&self, since: Option<u64>) -> Value {
        let mut st = self.lock();
        let start = st.scrollback.start();
        let end = st.scrollback.end();
        let requested = since.unwrap_or(st.legacy_cursor);
        let reset = requested < start || requested > end;
        let from = if reset { start } else { requested };
        let mut bytes = st.scrollback.read_from(from, usize::MAX);
        bytes.truncate(utf8_safe_len(&bytes));
        let next = from + bytes.len() as u64;
        if since.is_none() {
            st.legacy_cursor = next;
        }
        json!({
            "output": String::from_utf8_lossy(&bytes),
            "next": next,
            "reset": reset && since.is_some(),
            "exited": st.exited,
            "running_agent": st.meta.running_agent,
            "last_event": st.meta.last_event,
        })
    }

    /// Entry for `pty.list` and the `/events` feed.
    pub fn info(&self) -> Value {
        let st = self.lock();
        json!({
            "pty_id": self.id,
            "cols": st.meta.cols,
            "rows": st.meta.rows,
            "running_agent": st.meta.running_agent,
            "last_event": st.meta.last_event,
            "cwd": self.cwd,
            "exited": st.exited,
            "viewers": st.viewers.len(),
            "created_at": self.created_at,
        })
    }

    fn handle_control(&self, viewer: u64, text: &str) {
        let Ok(msg) = serde_json::from_str::<Value>(text) else {
            return;
        };
        let dimension = |key: &str| {
            msg.get(key)
                .and_then(|v| v.as_u64())
                .filter(|v| *v > 0)
                .map(|v| v.min(u16::MAX as u64) as u16)
        };
        match msg.get("type").and_then(|t| t.as_str()) {
            Some("resize") => {
                if let (Some(cols), Some(rows)) = (dimension("cols"), dimension("rows")) {
                    let claim = msg.get("claim").and_then(|c| c.as_bool()).unwrap_or(false);
                    self.set_viewer_size(viewer, cols, rows, claim);
                }
            }
            Some("focus") => self.claim_size(viewer),
            Some("input") => {
                if let Some(data) = msg.get("data").and_then(|d| d.as_str()) {
                    self.claim_size(viewer);
                    let _ = self.write_input(data.as_bytes().to_vec());
                }
            }
            _ => {}
        }
    }
}

impl Drop for PtySession {
    fn drop(&mut self) {
        self.hang_up();
    }
}

fn state_message(st: &SessionState) -> Value {
    json!({
        "type": "state",
        "cols": st.meta.cols,
        "rows": st.meta.rows,
        "running_agent": st.meta.running_agent,
        "last_event": st.meta.last_event,
    })
}

// --- Terminal WebSocket --------------------------------------------------------

/// Serves one viewer of a session until either side goes away.
///
/// Protocol: the server sends a `hello` text message (the offset its data starts
/// at, whether the viewer must reset, a mode prelude, and the current state),
/// then raw output as binary frames, plus `state`, `reset`, `exit` and `hb` text
/// messages. The viewer sends input as binary frames and `resize`/`focus` text
/// messages. Reconnecting with `since=<offset>` resumes without gaps or repeats,
/// unless the viewer is more than `REPLAY_BYTES` behind: then, like a new viewer,
/// it starts over from the recent output. `replay_to` marks where old output ends;
/// the viewer must not answer terminal queries before it (null: answer them all).
/// To show older output, a viewer reconnects without `since` and with a larger
/// `replay=<bytes>`; `history_start` tells it whether there is any.
pub fn serve_terminal(
    conn: Arc<WsConn>,
    mut reader: WsReader,
    session: Arc<PtySession>,
    viewer: u64,
    since: Option<u64>,
    replay: Option<usize>,
    instance: &str,
) {
    let viewed_before = session.attach_viewer(viewer);

    let input_session = session.clone();
    let input_conn = conn.clone();
    let input_thread = thread::spawn(move || {
        loop {
            match reader.next() {
                Ok(Incoming::Binary(bytes)) => {
                    input_session.claim_size(viewer);
                    let _ = input_session.write_input(bytes);
                }
                Ok(Incoming::Text(text)) => input_session.handle_control(viewer, &text),
                Ok(Incoming::Close) | Err(_) => break,
            }
        }
        input_conn.shutdown();
        input_session.wake();
    });

    match stream_output(&conn, &session, since, replay, viewed_before, instance) {
        Ok(Some((code, reason))) => conn.close(code, reason),
        _ => conn.shutdown(),
    }
    let _ = input_thread.join();
    session.detach_viewer(viewer);
}

fn stream_output(
    conn: &WsConn,
    session: &PtySession,
    since: Option<u64>,
    replay: Option<usize>,
    viewed_before: bool,
    instance: &str,
) -> io::Result<Option<(u16, &'static str)>> {
    let (mut cursor, mut seen_meta, hello) = {
        let st = session.lock();
        let start = st.scrollback.start();
        let end = st.scrollback.end();
        let resume = since.filter(|s| *s >= start && *s <= end && end - *s <= REPLAY_BYTES as u64);
        let reset = resume.is_none();
        let (cursor, prelude) = match resume {
            Some(offset) => (offset, String::new()),
            None => st.scrollback.replay_start(replay.unwrap_or(0).max(REPLAY_BYTES)),
        };
        let hello = json!({
            "type": "hello",
            "instance": instance,
            "pty_id": session.id,
            "offset": cursor,
            "reset": reset,
            "prelude": prelude,
            "history_start": start,
            "history_bytes": SCROLLBACK_BYTES,
            "replay_to": (reset && viewed_before).then_some(end),
            "exited": st.exited,
            "state": state_message(&st),
        });
        (cursor, st.meta_version, hello)
    };
    conn.send_text(&hello.to_string())?;

    let mut sent_exit = false;
    loop {
        let mut texts: Vec<String> = Vec::new();
        let mut data: Vec<u8> = Vec::new();
        let mut finish = None;
        {
            let mut st = session.lock();
            let deadline = Instant::now() + HEARTBEAT;
            loop {
                if conn.is_closed() {
                    return Ok(None);
                }
                if st.terminated {
                    finish = Some((CLOSE_TERMINATED, "session closed"));
                    break;
                }
                if cursor < st.scrollback.start() {
                    // This viewer fell behind what is kept; start it over.
                    let (offset, prelude) = st.scrollback.replay_start(REPLAY_BYTES);
                    texts.push(json!({ "type": "reset", "offset": offset, "prelude": prelude }).to_string());
                    cursor = offset;
                }
                if st.meta_version != seen_meta {
                    seen_meta = st.meta_version;
                    texts.push(state_message(&st).to_string());
                }
                if cursor < st.scrollback.end() {
                    data = st.scrollback.read_from(cursor, MAX_FRAME_BYTES);
                    cursor += data.len() as u64;
                } else if st.exited && !sent_exit {
                    sent_exit = true;
                    texts.push(json!({ "type": "exit" }).to_string());
                    finish = Some((CLOSE_EXITED, "process exited"));
                }
                if !texts.is_empty() || !data.is_empty() || finish.is_some() {
                    break;
                }
                let now = Instant::now();
                if now >= deadline {
                    texts.push(r#"{"type":"hb"}"#.to_string());
                    break;
                }
                st = session
                    .changed
                    .wait_timeout(st, deadline - now)
                    .unwrap_or_else(|e| e.into_inner())
                    .0;
            }
        }
        for text in &texts {
            conn.send_text(text)?;
        }
        if !data.is_empty() {
            conn.send_binary(&data)?;
        }
        if finish.is_some() {
            return Ok(finish);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mode_tracker_follows_sequences_split_across_chunks() {
        let mut tracker = ModeTracker::new();
        tracker.feed(b"hello \x1b[?10");
        tracker.feed(b"49h\x1b[?25l\x1b[?2004;1h");
        let prelude = tracker.prelude();
        assert!(prelude.starts_with("\x1b[?1049h"), "screen mode first: {prelude:?}");
        assert!(prelude.contains("\x1b[?25l"));
        assert!(prelude.contains("\x1b[?2004h"));
        assert!(prelude.contains("\x1b[?1h"));

        tracker.feed(b"\x1b[?1049l\x1b[?25h");
        let prelude = tracker.prelude();
        assert!(!prelude.contains("1049"), "back to defaults drops the mode: {prelude:?}");
        assert!(!prelude.contains("?25"));

        tracker.feed(b"\x1bc");
        assert_eq!(tracker.prelude(), "", "RIS resets everything");
    }

    #[test]
    fn scrollback_trims_at_line_starts_and_remembers_modes() {
        let mut sb = Scrollback::new(1000, 100);
        sb.push(b"\x1b[?1049h");
        for i in 0..200 {
            sb.push(format!("line {i:04}\r\n").as_bytes());
        }
        assert!(sb.start() > 0, "old output was trimmed");
        assert!(sb.end() - sb.start() <= 1100);
        let kept = sb.read_from(sb.start(), usize::MAX);
        assert!(kept.starts_with(b"line "), "kept output starts at a line: {:?}", &kept[..12]);
        assert_eq!(sb.prelude(), "\x1b[?1049h", "mode set in trimmed output is remembered");
        assert!(String::from_utf8_lossy(&kept).ends_with("line 0199\r\n"));
    }

    #[test]
    fn replay_starts_near_the_end_with_the_modes_in_effect_there() {
        let mut sb = Scrollback::new(100_000, 100);
        sb.push(b"\x1b[?2004hintro\r\n");
        assert_eq!(sb.replay_start(1000), (0, String::new()), "short output is replayed whole");
        for i in 0..200 {
            sb.push(format!("line {i:04}\r\n").as_bytes());
        }
        let (from, prelude) = sb.replay_start(1000);
        assert!(sb.end() - from <= 1000);
        assert!(sb.read_from(from, 5) == b"line ", "starts at a line");
        assert_eq!(prelude, "\x1b[?2004h", "mode set in skipped output is kept");
        assert_eq!(sb.start(), 0, "nothing is discarded");
    }

    #[test]
    fn scrollback_reads_are_clamped_to_kept_range() {
        let mut sb = Scrollback::new(16, 4);
        sb.push(b"0123456789");
        assert_eq!(sb.read_from(4, 3), b"456");
        assert_eq!(sb.read_from(100, 3), b"");
        sb.push(b"abcdefghijklmnopqrstuvwxyz");
        assert!(sb.start() > 0);
        assert_eq!(sb.read_from(0, 2), sb.read_from(sb.start(), 2));
    }

    #[test]
    fn utf8_safe_len_holds_back_unfinished_sequences() {
        let euro = "€".as_bytes(); // E2 82 AC
        assert_eq!(utf8_safe_len(b"abc"), 3);
        assert_eq!(utf8_safe_len(euro), 3);
        assert_eq!(utf8_safe_len(&euro[..1]), 0);
        assert_eq!(utf8_safe_len(&[b'a', euro[0], euro[1]]), 1);
        let face = "😀".as_bytes();
        assert_eq!(utf8_safe_len(face), 4);
        assert_eq!(utf8_safe_len(&face[..3]), 0);
        assert_eq!(utf8_safe_len(b""), 0);
    }
}
