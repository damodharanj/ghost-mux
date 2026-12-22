// Client side of an agent chat: one WebSocket per chat (`/chat`), kept across
// tab switches, that reduces the server's event log into renderable items and
// resumes from the last event it saw after any disconnect.

import { wsBaseUrl } from './terminalSession';
import { reportUnauthorized } from './security';

export const AGENT_ICON = { claude: '✻', agy: '◆', pi: 'π' };

const stores = {};

export function getChatStore(chatId, serverUrl) {
  const key = `${serverUrl}|${chatId}`;
  if (!stores[key]) stores[key] = createChatStore(chatId, serverUrl, () => delete stores[key]);
  return stores[key];
}

// Closes this page's connection to a chat; the chat itself keeps running.
export function dropChatStore(chatId) {
  Object.keys(stores)
    .filter((key) => key.endsWith(`|${chatId}`))
    .forEach((key) => stores[key].close());
}

function createChatStore(chatId, serverUrl, onClosed) {
  let items = [];
  let tools = new Map(); // tool id -> index in items
  let asks = new Map(); // permission id -> index in items
  let planIndex = -1;
  let state = null;
  let next = null;
  // connecting | open | retrying | gone (unknown to the server) | ended (closed for everyone)
  let conn = 'connecting';
  let error = null;
  let socket = null;
  let retryTimer = null;
  let delay = 500;
  let closed = false;
  const listeners = new Set();
  let snapshot = { items, state, conn, error };
  let scheduled = false;

  const publish = () => {
    snapshot = { items: items.slice(), state, conn, error };
    listeners.forEach((fn) => fn());
  };
  // Many small deltas arrive together: render at most once a frame (and at
  // once when the page is hidden, where animation frames don't run).
  const emit = () => {
    if (document.visibilityState !== 'visible') return publish();
    if (scheduled) return;
    scheduled = true;
    requestAnimationFrame(() => {
      scheduled = false;
      publish();
    });
  };

  const reset = () => {
    items = [];
    tools = new Map();
    asks = new Map();
    planIndex = -1;
  };

  const replace = (index, patch) => {
    items[index] = { ...items[index], ...patch };
  };

  const reduce = (ev) => {
    const key = ev.seq;
    const last = items[items.length - 1];
    switch (ev.type) {
      case 'user':
        items.push({ kind: 'user', key, text: ev.text, via: ev.via });
        break;
      case 'text':
      case 'thinking':
        if (last && last.kind === ev.type && last.msg === ev.msg) {
          replace(items.length - 1, { text: last.text + ev.delta });
        } else {
          items.push({ kind: ev.type, key, msg: ev.msg, text: ev.delta, via: ev.via });
        }
        break;
      case 'tool': {
        const { type: _t, seq: _s, ts: _ts, ...fields } = ev;
        const index = tools.get(ev.id);
        if (index === undefined) {
          tools.set(ev.id, items.length);
          items.push({ kind: 'tool', key, ...fields });
        } else {
          replace(index, fields);
        }
        break;
      }
      case 'permission':
        asks.set(ev.id, items.length);
        items.push({ kind: 'permission', key, ...ev, resolved: null });
        break;
      case 'permission_done': {
        const index = asks.get(ev.id);
        if (index !== undefined) replace(index, { resolved: ev.choice, option: ev.option });
        break;
      }
      case 'plan':
        if (planIndex >= 0) {
          replace(planIndex, { entries: ev.entries });
        } else {
          planIndex = items.length;
          items.push({ kind: 'plan', key, entries: ev.entries });
        }
        break;
      case 'turn_end':
        items.push({ kind: 'turn', key, stop: ev.stop, cost: ev.cost_usd, duration: ev.duration_ms, error: ev.error });
        planIndex = -1;
        break;
      case 'error':
        items.push({ kind: 'error', key, text: ev.message, via: ev.via });
        break;
      case 'info':
        items.push({ kind: 'info', key, text: ev.text, marker: ev.marker });
        break;
      case 'exit':
        items.push({ kind: 'exit', key, code: ev.code, text: ev.message });
        break;
      default:
        break;
    }
  };

  const setConn = (value) => {
    if (conn !== value) {
      conn = value;
      emit();
    }
  };

  const scheduleRetry = () => {
    clearTimeout(retryTimer);
    setConn('retrying');
    retryTimer = setTimeout(open, delay);
    delay = Math.min(delay * 2, 5000);
  };

  function open() {
    if (closed) return;
    if (socket) {
      socket.onopen = socket.onmessage = socket.onclose = socket.onerror = null;
      try {
        socket.close();
      } catch {
        // already closed
      }
    }
    const since = next === null ? '' : `&since=${next}`;
    const s = new WebSocket(`${wsBaseUrl(serverUrl)}/chat?chat_id=${encodeURIComponent(chatId)}${since}`);
    socket = s;
    s.onmessage = (event) => {
      let msg;
      try {
        msg = JSON.parse(event.data);
      } catch {
        return;
      }
      switch (msg.type) {
        case 'hello':
          delay = 500;
          if (msg.reset) reset();
          next = msg.from;
          state = msg.state;
          conn = 'open';
          emit();
          break;
        case 'events':
          msg.events.forEach(reduce);
          next = msg.next;
          emit();
          break;
        case 'state':
          state = msg.state;
          emit();
          break;
        case 'error':
          if (msg.code === 'unauthorized') reportUnauthorized();
          else if (msg.code === 'not_found') setConn('gone');
          else {
            error = { text: msg.message, at: Date.now() };
            emit();
          }
          break;
        default:
          break;
      }
    };
    s.onclose = (event) => {
      if (socket !== s) return;
      socket = null;
      if (event.code === 4410) return setConn('ended');
      if (event.code === 4404) return setConn('gone');
      if (event.code === 4401) delay = 5000;
      scheduleRetry();
    };
  }

  const onWake = () => {
    if (closed || document.visibilityState !== 'visible') return;
    if (!socket && (conn === 'retrying' || conn === 'connecting')) {
      delay = 500;
      open();
    } else if (scheduled === false) {
      publish();
    }
  };
  document.addEventListener('visibilitychange', onWake);
  window.addEventListener('online', onWake);
  open();

  return {
    chatId,
    subscribe(fn) {
      listeners.add(fn);
      return () => listeners.delete(fn);
    },
    getSnapshot: () => snapshot,
    send(message) {
      if (!socket || socket.readyState !== WebSocket.OPEN) return false;
      socket.send(JSON.stringify(message));
      return true;
    },
    clearError() {
      error = null;
      emit();
    },
    close() {
      closed = true;
      clearTimeout(retryTimer);
      document.removeEventListener('visibilitychange', onWake);
      window.removeEventListener('online', onWake);
      if (socket) {
        socket.onclose = null;
        try {
          socket.close();
        } catch {
          // already closed
        }
      }
      socket = null;
      onClosed();
    },
  };
}
