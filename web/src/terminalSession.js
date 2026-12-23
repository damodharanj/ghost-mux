// A terminal view of one server session, kept alive across React re-mounts.
//
// The server streams raw output as binary WebSocket frames and keeps a scrollback
// ring addressed by byte offset. This view remembers the offset it has written up
// to, so a reconnect (network change, phone screen lock, server hiccup) resumes
// exactly where it stopped. A fresh view, or one that is far behind, starts from
// the session's recent output instead of its whole history; scrolling to the top
// loads more of it.

import { Terminal } from 'xterm';
import { FitAddon } from 'xterm-addon-fit';
import { reportUnauthorized } from './security';

const THEME = {
  background: '#0f0f11',
  foreground: '#d4d4d8',
  cursor: '#d4d4d8',
  cursorAccent: '#0f0f11',
  selectionBackground: 'rgba(255, 255, 255, 0.16)',
  black: '#27272a',
  red: '#e5675e',
  green: '#4cb782',
  yellow: '#d6a454',
  blue: '#608ce6',
  magenta: '#b48ead',
  cyan: '#5fb3b3',
  white: '#e4e4e7',
  brightBlack: '#71717a',
};

// The server sends a heartbeat every 15s; this much silence means the link is dead.
const STALE_MS = 40000;
// After the page was in the background, reconnect if the socket has been this quiet.
const RESUME_QUIET_MS = 20000;
const MAX_RETRY_MS = 5000;

const CLOSE_EXITED = 4000;
const CLOSE_NOT_FOUND = 4404;
const CLOSE_TERMINATED = 4410;
const CLOSE_UNAUTHORIZED = 4401;

// Answers xterm generates to a program's queries (cursor position, device
// attributes, mode and colour reports), as opposed to typed input.
// oxlint-disable-next-line no-control-regex
const QUERY_REPLY = /^\u001b(?:\[[?>=]?[\d;]*(?:[Rcnt]|\$y)|[P\]])/;

const encoder = new TextEncoder();
const liveSessions = new Set();

// Phones suspend sockets in the background and networks change under us: check
// every session the moment the page is usable again instead of waiting on a timer.
function checkAllSessions() {
  for (const session of liveSessions) session.checkConnection();
}
if (typeof window !== 'undefined') {
  document.addEventListener('visibilitychange', () => {
    if (document.visibilityState === 'visible') checkAllSessions();
  });
  window.addEventListener('online', checkAllSessions);
  window.addEventListener('pageshow', checkAllSessions);
  window.addEventListener('focus', checkAllSessions);
}

/** Reconnects every terminal now (e.g. right after logging in again). */
export function reconnectAllSessions() {
  checkAllSessions();
}

/** The per-run counter at the end of a server PTY id, for display. */
export function shortPtyId(ptyId) {
  const text = String(ptyId ?? '');
  const dash = text.lastIndexOf('-');
  return dash >= 0 ? text.slice(dash + 1) : text;
}

export function wsBaseUrl(serverUrl) {
  return serverUrl.replace(/^http/, 'ws');
}

// Touch drags become wheel events on xterm's screen, so xterm itself decides what
// a scroll means: move through scrollback, report the wheel to a program that
// tracks the mouse, or send arrow keys to a full-screen program.
function attachTouchScroll(container, term) {
  let lastX = 0;
  let lastY = null;
  let startX = 0;
  let startY = 0;
  let lastTime = 0;
  let scrolling = false;
  let velocity = 0;
  let glide = null;

  const wheel = (deltaY, clientX, clientY) => {
    const target = term.element?.querySelector('.xterm-screen') || term.element;
    if (!target || deltaY === 0) return;
    target.dispatchEvent(new WheelEvent('wheel', {
      deltaY,
      deltaMode: WheelEvent.DOM_DELTA_PIXEL,
      clientX,
      clientY,
      bubbles: true,
      cancelable: true,
    }));
  };

  const stopGlide = () => {
    if (glide) cancelAnimationFrame(glide);
    glide = null;
  };

  container.addEventListener('touchstart', (e) => {
    stopGlide();
    if (e.touches.length !== 1) {
      lastY = null;
      return;
    }
    const t = e.touches[0];
    startX = lastX = t.clientX;
    startY = lastY = t.clientY;
    lastTime = performance.now();
    scrolling = false;
    velocity = 0;
    // xterm's own touch handling would scroll the viewport a second time.
    e.stopPropagation();
  }, { capture: true, passive: true });

  container.addEventListener('touchmove', (e) => {
    if (lastY === null || e.touches.length !== 1) return;
    const t = e.touches[0];
    if (!scrolling) {
      const dy = Math.abs(t.clientY - startY);
      // Below the threshold it is still a tap (which focuses and opens the keyboard).
      if (dy < 8 || dy < Math.abs(t.clientX - startX)) return;
      scrolling = true;
    }
    e.preventDefault();
    e.stopPropagation();
    const now = performance.now();
    const delta = lastY - t.clientY;
    const dt = Math.max(1, now - lastTime);
    velocity = 0.8 * (delta / dt) + 0.2 * velocity;
    lastX = t.clientX;
    lastY = t.clientY;
    lastTime = now;
    wheel(delta, t.clientX, t.clientY);
  }, { capture: true, passive: false });

  const end = (e) => {
    if (lastY === null) return;
    if (scrolling) {
      e.stopPropagation();
      let v = velocity;
      let prev = performance.now();
      const x = lastX;
      const y = lastY;
      const step = (now) => {
        const dt = now - prev;
        prev = now;
        v *= Math.pow(0.94, dt / 16);
        if (Math.abs(v) < 0.05) {
          glide = null;
          return;
        }
        wheel(v * dt, x, y);
        glide = requestAnimationFrame(step);
      };
      if (Math.abs(v) > 0.2) glide = requestAnimationFrame(step);
    }
    lastY = null;
    scrolling = false;
  };
  container.addEventListener('touchend', end, { capture: true });
  container.addEventListener('touchcancel', end, { capture: true });
}

export function createTerminalSession({ ptyId, serverUrl, onPtyEvent }) {
  const term = new Terminal({
    cursorBlink: true,
    fontFamily: "'JetBrains Mono', Menlo, Monaco, monospace",
    fontSize: window.innerWidth <= 768 ? 12 : 12.5,
    lineHeight: 1.2,
    scrollback: 10000,
    theme: THEME,
  });
  const fitAddon = new FitAddon();
  term.loadAddon(fitAddon);

  const container = document.createElement('div');
  container.className = 'terminal-container';
  term.open(container);

  const statusEl = document.createElement('div');
  statusEl.className = 'terminal-status';
  statusEl.hidden = true;
  container.appendChild(statusEl);

  const jumpEl = document.createElement('button');
  jumpEl.type = 'button';
  jumpEl.className = 'terminal-jump';
  jumpEl.title = 'Jump to latest output';
  jumpEl.setAttribute('aria-label', 'Jump to latest output');
  jumpEl.textContent = '↓';
  jumpEl.hidden = true;
  jumpEl.addEventListener('click', () => {
    following = true;
    term.scrollToBottom();
    jumpEl.hidden = true;
  });
  container.appendChild(jumpEl);

  attachTouchScroll(container, term);

  let ws = null;
  let offset = null; // absolute offset just past the last byte written to `term`
  let replayTo = null; // output before this offset is old: its queries were answered already
  // Older output is loaded when the user scrolls to the top. xterm can't insert
  // lines above, so the view is rebuilt from a longer replay and scrolled back.
  let heldFrom = null; // offset of the oldest output in `term`
  let history = null; // { start, bytes }: what the server keeps
  let loading = null; // { replay, fromBottom } while older output is being loaded
  let instance = null;
  let endedReason = null; // 'exited' | 'closed' | 'not_found'
  let disposed = false;
  let retryTimer = null;
  let retryDelay = 250;
  let staleTimer = null;
  let lastMessageAt = 0;
  let wantsClaim = false;
  let fitRetry = null;
  let fitAttempts = 0;

  const setStatus = (text, kind) => {
    statusEl.hidden = !text;
    statusEl.textContent = text || '';
    statusEl.dataset.kind = kind || '';
  };

  const atBottom = () => {
    const buffer = term.buffer.active;
    return buffer.viewportY >= buffer.baseY;
  };
  const updateJump = () => {
    jumpEl.hidden = !(term.buffer.active.type === 'normal' && !atBottom());
  };

  // Whether this view keeps showing the newest output. Only the user scrolling
  // away turns it off. xterm itself can leave the viewport above the newest line
  // after a reflow (and then stops following output), which happens whenever
  // another device takes over the size, so any drift the user didn't cause is undone.
  let following = true;
  let userScrollUntil = 0;
  let pointerHeld = false;
  const markUserScroll = () => {
    userScrollUntil = performance.now() + 400;
  };
  const userIsScrolling = () => pointerHeld || performance.now() < userScrollUntil;
  const keepFollowing = () => {
    if (following && !atBottom()) term.scrollToBottom();
    updateJump();
  };
  const onViewportScroll = () => {
    if (userIsScrolling()) {
      following = atBottom();
      updateJump();
      loadOlder();
    } else {
      keepFollowing();
    }
  };
  const onPointerUp = () => {
    if (!pointerHeld) return;
    pointerHeld = false;
    markUserScroll();
  };
  term.element?.querySelector('.xterm-viewport')?.addEventListener('scroll', onViewportScroll, { passive: true });
  container.addEventListener('wheel', (e) => {
    markUserScroll();
    if (e.deltaY < 0) loadOlder();
  }, { capture: true, passive: true });
  // Only a press on the scrollbar scrolls; a click in the text just focuses
  // (and may take over the size, which reflows).
  container.addEventListener('pointerdown', (e) => {
    if (!e.target?.classList?.contains('xterm-viewport')) return;
    pointerHeld = true;
    markUserScroll();
  }, { capture: true, passive: true });
  window.addEventListener('pointerup', onPointerUp, { passive: true });
  window.addEventListener('pointercancel', onPointerUp, { passive: true });
  container.addEventListener('keydown', (e) => {
    if (e.shiftKey && ['PageUp', 'PageDown', 'Home', 'End'].includes(e.key)) markUserScroll();
  }, { capture: true });
  term.onWriteParsed(keepFollowing);

  const loadOlder = () => {
    const buffer = term.buffer.active;
    if (loading || replayTo !== null || offset === null || !history || endedReason) return;
    if (buffer.type !== 'normal' || buffer.viewportY > 0 || ws?.readyState !== WebSocket.OPEN) return;
    // Nothing older on the server, or no room for it here.
    if (heldFrom <= Math.max(history.start, offset - history.bytes)) return;
    if (buffer.baseY >= term.options.scrollback) return;
    loading = { replay: (offset - heldFrom) * 2, fromBottom: buffer.baseY - buffer.viewportY };
    container.classList.add('loading-history');
    offset = null;
    reconnect();
    setStatus('Loading earlier output…');
  };

  // The replay has been drawn: go back to the line the user was looking at.
  const finishLoading = () => {
    if (!loading) return;
    const { fromBottom } = loading;
    loading = null;
    container.classList.remove('loading-history');
    setStatus(null);
    if (fromBottom !== null) {
      following = fromBottom === 0;
      term.scrollToLine(Math.max(0, term.buffer.active.baseY - fromBottom));
    }
    updateJump();
  };

  const send = (payload) => {
    if (ws && ws.readyState === WebSocket.OPEN) {
      ws.send(payload);
      return true;
    }
    return false;
  };
  const sendJson = (message) => send(JSON.stringify(message));

  // Whether this view is the one the user is looking at right now.
  const inUse = () => container.isConnected && document.visibilityState === 'visible' && document.hasFocus();

  // Tells the server what this view would fit. The server sizes the PTY for the
  // viewer that last typed or focused (`claim`), and every view follows that size.
  // A claim is kept until it has actually been sent.
  const fit = (claim = false) => {
    wantsClaim = wantsClaim || Boolean(claim);
    if (!container.isConnected) return;
    let dims;
    try {
      dims = fitAddon.proposeDimensions();
    } catch {
      dims = null;
    }
    if (!dims || !Number.isFinite(dims.cols) || !Number.isFinite(dims.rows) || dims.cols < 2 || dims.rows < 1) {
      // Not laid out or fonts not measured yet: try again shortly.
      if (!fitRetry && fitAttempts < 30) {
        fitAttempts += 1;
        fitRetry = requestAnimationFrame(() => {
          fitRetry = null;
          fit();
        });
      }
      return;
    }
    fitAttempts = 0;
    if (sendJson({ type: 'resize', cols: dims.cols, rows: dims.rows, claim: wantsClaim })) {
      wantsClaim = false;
    } else if (term.cols !== dims.cols || term.rows !== dims.rows) {
      // Until the server says otherwise, show what fits here.
      term.resize(dims.cols, dims.rows);
    }
  };

  const applyServerSize = (cols, rows) => {
    if (cols > 0 && rows > 0 && (term.cols !== cols || term.rows !== rows)) {
      term.resize(cols, rows);
      keepFollowing();
    }
  };

  const applyState = (state) => {
    if (!state) return;
    applyServerSize(state.cols, state.rows);
    if (api.onPtyEvent) api.onPtyEvent(ptyId, state.running_agent, state.last_event);
  };

  const startOver = (prelude) => {
    term.reset();
    following = true;
    if (prelude) term.write(prelude);
  };

  const end = (reason) => {
    if (endedReason) return;
    endedReason = reason;
    finishLoading();
    clearTimeout(retryTimer);
    clearTimeout(staleTimer);
    liveSessions.delete(api);
    if (reason === 'exited') {
      term.write('\r\n\x1b[2m[process exited]\x1b[0m\r\n');
      setStatus('Process exited', 'ended');
    } else if (reason === 'closed') {
      setStatus('Session was closed', 'ended');
    } else {
      setStatus('Session no longer exists on the server', 'ended');
    }
  };

  const handleMessage = (msg) => {
    switch (msg.type) {
      case 'hello': {
        if (msg.reset || (instance !== null && msg.instance !== instance)) startOver(msg.prelude);
        instance = msg.instance;
        offset = msg.offset;
        history = { start: msg.history_start, bytes: msg.history_bytes };
        if (msg.reset) {
          heldFrom = offset;
          replayTo = msg.replay_to > offset ? msg.replay_to : null;
        }
        retryDelay = 250;
        setStatus(loading ? 'Loading earlier output…' : null);
        if (replayTo === null) finishLoading();
        applyState(msg.state);
        fit(inUse());
        break;
      }
      case 'state':
        applyState(msg);
        break;
      case 'reset':
        // This view fell behind what the server keeps.
        startOver(msg.prelude);
        offset = msg.offset;
        heldFrom = offset;
        break;
      case 'exit':
        end('exited');
        break;
      case 'error':
        if (msg.code === 'not_found') end('not_found');
        break;
      default:
        break; // 'hb'
    }
  };

  const armStale = () => {
    clearTimeout(staleTimer);
    staleTimer = setTimeout(() => reconnect(), STALE_MS);
  };

  const connect = () => {
    if (endedReason || disposed) return;
    clearTimeout(retryTimer);
    let url = `${wsBaseUrl(api.serverUrl)}/ws?pty_id=${encodeURIComponent(ptyId)}`;
    if (offset !== null) url += `&since=${offset}`;
    else if (loading) url += `&replay=${loading.replay}`;
    const socket = new WebSocket(url);
    socket.binaryType = 'arraybuffer';
    ws = socket;
    lastMessageAt = Date.now();

    socket.onopen = () => {
      if (ws === socket) armStale();
    };
    socket.onmessage = (event) => {
      if (ws !== socket) return;
      lastMessageAt = Date.now();
      armStale();
      if (typeof event.data === 'string') {
        let msg;
        try {
          msg = JSON.parse(event.data);
        } catch {
          return;
        }
        handleMessage(msg);
        return;
      }
      const bytes = new Uint8Array(event.data);
      if (offset !== null) offset += bytes.byteLength;
      const parsedTo = offset;
      term.write(bytes, () => {
        if (replayTo === null || parsedTo < replayTo) return;
        replayTo = null;
        finishLoading();
      });
    };
    socket.onclose = (event) => {
      if (ws !== socket) return;
      ws = null;
      clearTimeout(staleTimer);
      if (endedReason || disposed) return;
      if (event.code === CLOSE_EXITED) return end('exited');
      if (event.code === CLOSE_NOT_FOUND) return end('not_found');
      if (event.code === CLOSE_TERMINATED) return end('closed');
      if (event.code === CLOSE_UNAUTHORIZED) {
        // Keeps retrying (slowly) until the user signs in again.
        reportUnauthorized();
        setStatus('Locked — sign in to continue', 'warn');
        retryDelay = MAX_RETRY_MS;
        retryTimer = setTimeout(connect, retryDelay);
        return;
      }
      setStatus('Reconnecting…', 'warn');
      retryTimer = setTimeout(connect, retryDelay);
      retryDelay = Math.min(retryDelay * 2, MAX_RETRY_MS);
    };
    socket.onerror = () => {}; // onclose follows
  };

  // Drops the current socket without waiting for it to report closing, which a
  // socket killed while the phone was asleep may never do.
  const reconnect = () => {
    if (endedReason || disposed) return;
    const old = ws;
    ws = null;
    if (old) {
      old.onopen = old.onmessage = old.onclose = old.onerror = null;
      try {
        old.close();
      } catch {
        // already closed
      }
    }
    clearTimeout(staleTimer);
    clearTimeout(retryTimer);
    retryDelay = 250;
    setStatus('Reconnecting…', 'warn');
    connect();
  };

  const sendInput = (data) => {
    if (endedReason || !data) return;
    if (send(encoder.encode(data))) return;
    // Not connected this instant: deliver over HTTP so the keystroke isn't lost.
    fetch(`${api.serverUrl}/api`, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ method: 'pty.write', params: { pty_id: ptyId, input: data } }),
    }).then((r) => {
      if (r.status === 401) reportUnauthorized();
    }).catch((err) => console.error('PTY write failed', err));
  };

  term.onData((data) => {
    // Answering a replayed query would type the answer into the running program.
    if (replayTo !== null && QUERY_REPLY.test(data)) return;
    following = true;
    if (loading) loading.fromBottom = null; // typing returns to the newest output
    sendInput(api.transformInput ? api.transformInput(data) : data);
  });
  // Mouse reports in legacy encodings are raw bytes, not UTF-8 text.
  term.onBinary((data) => {
    send(Uint8Array.from(data, (c) => c.charCodeAt(0) & 0xff));
  });
  term.textarea?.addEventListener('focus', () => sendJson({ type: 'focus' }));

  const api = {
    ptyId,
    serverUrl,
    term,
    fitAddon,
    container,
    onPtyEvent,
    transformInput: null,
    sendRaw: sendInput,
    fit,
    get endedReason() {
      return endedReason;
    },
    // Puts the view into `parent` (a React-managed element) and sizes it.
    mount(parent) {
      if (container.parentNode !== parent) parent.appendChild(container);
      requestAnimationFrame(() => fit(inUse()));
    },
    checkConnection() {
      if (endedReason || disposed) return;
      if (!ws || ws.readyState === WebSocket.CLOSING || ws.readyState === WebSocket.CLOSED) {
        reconnect();
      } else if (ws.readyState === WebSocket.OPEN && Date.now() - lastMessageAt > RESUME_QUIET_MS) {
        reconnect();
      }
    },
    close() {
      disposed = true;
      liveSessions.delete(api);
      clearTimeout(retryTimer);
      clearTimeout(staleTimer);
      if (fitRetry) cancelAnimationFrame(fitRetry);
      window.removeEventListener('pointerup', onPointerUp);
      window.removeEventListener('pointercancel', onPointerUp);
      if (ws) {
        ws.onopen = ws.onmessage = ws.onclose = ws.onerror = null;
        ws.close();
        ws = null;
      }
      term.dispose();
      container.remove();
    },
  };

  liveSessions.add(api);
  connect();
  return api;
}
