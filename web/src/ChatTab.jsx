import React, { memo, useContext, useEffect, useLayoutEffect, useRef, useState, useSyncExternalStore } from 'react';
import { AGENT_ICON, getChatStore } from './chatSession';
import { WorkspaceContext } from './workspaceContext';
import { Icon } from './icons';

const STATUS_LABEL = {
  starting: 'Starting…',
  idle: 'Ready',
  running: 'Working…',
  waiting: 'Needs your answer',
  exited: 'Stopped',
  terminal: 'In the terminal',
  switching: 'Switching…',
};

// --- Markdown (the small subset agents actually use) ---------------------------

function renderInline(text, keyBase) {
  const out = [];
  const pattern = /(`[^`\n]+`)|(\*\*[^*\n]+\*\*)|(\[[^\]\n]+\]\((https?:\/\/[^)\s]+)\))/g;
  let last = 0;
  let match;
  let i = 0;
  while ((match = pattern.exec(text))) {
    if (match.index > last) out.push(text.slice(last, match.index));
    const key = `${keyBase}-${i++}`;
    if (match[1]) out.push(<code key={key}>{match[1].slice(1, -1)}</code>);
    else if (match[2]) out.push(<strong key={key}>{match[2].slice(2, -2)}</strong>);
    else if (match[3]) {
      const label = match[3].slice(1, match[3].indexOf(']('));
      out.push(<a key={key} href={match[4]} target="_blank" rel="noreferrer noopener">{label}</a>);
    }
    last = pattern.lastIndex;
  }
  if (last < text.length) out.push(text.slice(last));
  return out;
}

function renderBlocks(text, keyBase) {
  const blocks = [];
  const lines = text.split('\n');
  let para = [];
  let list = null;
  const flushPara = () => {
    if (para.length) {
      const k = `${keyBase}-p${blocks.length}`;
      blocks.push(<p key={k}>{renderInline(para.join('\n'), k)}</p>);
      para = [];
    }
  };
  const flushList = () => {
    if (list) {
      const k = `${keyBase}-l${blocks.length}`;
      const items = list.items.map((item, i) => <li key={i}>{renderInline(item, `${k}-${i}`)}</li>);
      blocks.push(list.ordered ? <ol key={k}>{items}</ol> : <ul key={k}>{items}</ul>);
      list = null;
    }
  };
  for (const line of lines) {
    const heading = /^(#{1,4})\s+(.*)$/.exec(line);
    const bullet = /^\s*[-*]\s+(.*)$/.exec(line);
    const numbered = /^\s*\d+[.)]\s+(.*)$/.exec(line);
    if (heading) {
      flushPara();
      flushList();
      const k = `${keyBase}-h${blocks.length}`;
      blocks.push(<div key={k} className={`chat-md-h chat-md-h${heading[1].length}`}>{renderInline(heading[2], k)}</div>);
    } else if (bullet || numbered) {
      flushPara();
      const ordered = Boolean(numbered);
      if (list && list.ordered !== ordered) flushList();
      if (!list) list = { ordered, items: [] };
      list.items.push((bullet || numbered)[1]);
    } else if (!line.trim()) {
      flushPara();
      flushList();
    } else {
      flushList();
      para.push(line);
    }
  }
  flushPara();
  flushList();
  return blocks;
}

function CodeBlock({ lang, code }) {
  const [copied, setCopied] = useState(false);
  const copy = () => {
    if (!navigator.clipboard) return;
    navigator.clipboard.writeText(code).then(() => {
      setCopied(true);
      setTimeout(() => setCopied(false), 1500);
    }).catch(() => {});
  };
  return (
    <div className="chat-codeblock">
      <div className="chat-codeblock-head">
        <span>{lang || 'code'}</span>
        <button type="button" onClick={copy} aria-label="Copy code">
          <Icon name={copied ? 'check' : 'copy'} size={13} /> {copied ? 'Copied' : 'Copy'}
        </button>
      </div>
      <pre className="chat-code">{code}</pre>
    </div>
  );
}

function Markdown({ text }) {
  // Split on fence lines, keeping each fence's info string: prose, lang, code, lang, prose, …
  const parts = text.split(/^```([^\n]*)\n?/m);
  const segments = [{ text: parts[0] }];
  for (let j = 1; j < parts.length; j += 2) segments.push({ lang: parts[j].trim(), text: parts[j + 1] || '' });
  // Even segments are prose, odd ones code (an unclosed fence is still code).
  return (
    <div className="chat-md">
      {segments.map((seg, i) =>
        i % 2 === 1 ? (
          <CodeBlock key={i} lang={seg.lang} code={seg.text.replace(/\n$/, '')} />
        ) : (
          <React.Fragment key={i}>{renderBlocks(seg.text, `b${i}`)}</React.Fragment>
        )
      )}
    </div>
  );
}

// --- Tool input previews ------------------------------------------------------

function pick(input, keys) {
  if (!input || typeof input !== 'object') return null;
  for (const key of keys) if (typeof input[key] === 'string' && input[key]) return input[key];
  return null;
}

function ToolInput({ input }) {
  if (input === null || input === undefined) return null;
  const command = pick(input, ['command', 'CommandLine', 'cmd']);
  if (command) return <pre className="chat-tool-pre">$ {command}</pre>;
  const oldText = pick(input, ['old_string', 'oldText', 'TargetContent']);
  const newText = pick(input, ['new_string', 'newText', 'ReplacementContent']);
  if (oldText !== null || newText !== null) {
    return (
      <pre className="chat-tool-pre chat-diff">
        {(oldText || '').split('\n').map((l, i) => <div key={`o${i}`} className="del">- {l}</div>)}
        {(newText || '').split('\n').map((l, i) => <div key={`n${i}`} className="add">+ {l}</div>)}
      </pre>
    );
  }
  const content = pick(input, ['content', 'Content', 'CodeContent']);
  if (content) return <pre className="chat-tool-pre">{content.length > 4000 ? `${content.slice(0, 4000)}\n…` : content}</pre>;
  const json = JSON.stringify(input, null, 2);
  if (!json || json === '{}') return null;
  return <pre className="chat-tool-pre">{json.length > 4000 ? `${json.slice(0, 4000)}\n…` : json}</pre>;
}

// --- Items --------------------------------------------------------------------

// Items the agent produced sit in the assistant column; the first one of a turn
// carries the agent's avatar.
const ASSISTANT_KINDS = new Set(['text', 'thinking', 'tool', 'permission', 'plan']);

function toolSummary(item) {
  const input = item.input;
  const title = item.title && item.title !== item.name ? item.title : '';
  if (title) return title;
  const command = pick(input, ['command', 'CommandLine', 'cmd']);
  if (command) return command;
  const path = pick(input, ['file_path', 'path', 'TargetFile', 'AbsolutePath', 'pattern', 'url', 'query']);
  return path || '';
}

function AgentAvatar({ agent, size = 28 }) {
  return (
    <span className={`agent-avatar agent-${agent || 'other'}`} style={{ width: size, height: size, fontSize: Math.round(size * 0.5) }} aria-hidden="true">
      {AGENT_ICON[agent] || '✦'}
    </span>
  );
}

const ChatItem = memo(function ChatItem({ item, onAnswer, lead, agent }) {
  const body = renderItem(item, onAnswer);
  if (!body) return null;
  const assistant = ASSISTANT_KINDS.has(item.kind);
  const wrapped = assistant ? (
    <div className={`chat-a ${lead ? 'chat-a-lead' : ''}`}>
      {lead && <div className="chat-a-avatar"><AgentAvatar agent={agent} /></div>}
      {body}
    </div>
  ) : body;
  if (!item.via) return wrapped;
  // Turns made in the agent's own UI, brought back from its transcript.
  return (
    <div className={`chat-via-terminal via-${item.kind}`} title="Made in the terminal">
      {wrapped}
      {item.kind === 'user' && <span className="chat-via-label"><Icon name="terminal" size={11} /> typed in the terminal</span>}
    </div>
  );
});

function renderItem(item, onAnswer) {
  switch (item.kind) {
    case 'user':
      return <div className="chat-user"><div className="chat-user-bubble">{item.text}</div></div>;
    case 'text':
      return <div className="chat-assistant"><Markdown text={item.text} /></div>;
    case 'thinking':
      return (
        <details className="chat-thinking">
          <summary><Icon name="brain" size={14} /> Thinking <Icon name="chevronRight" size={13} className="chat-chevron" /></summary>
          <div className="chat-thinking-body">{item.text}</div>
        </details>
      );
    case 'tool': {
      const status = item.status || 'running';
      return (
        <details className={`chat-tool chat-tool-${status}`}>
          <summary>
            <span className={`chat-tool-icon ${status}`}>
              {status === 'done' ? <Icon name="check" size={12} strokeWidth={2.4} /> : status === 'error' ? <Icon name="x" size={12} strokeWidth={2.4} /> : <span className="chat-tool-spinner" />}
            </span>
            <span className="chat-tool-name">{item.name || 'Tool'}</span>
            <span className="chat-tool-title">{toolSummary(item)}</span>
            <Icon name="chevronRight" size={13} className="chat-chevron" />
          </summary>
          <div className="chat-tool-body">
            <ToolInput input={item.input} />
            {item.output && <pre className="chat-tool-pre chat-tool-output">{item.output}</pre>}
          </div>
        </details>
      );
    }
    case 'permission':
      return (
        <div className={`chat-permission ${item.resolved ? 'resolved' : ''}`}>
          <div className="chat-permission-head">
            <span className="chat-permission-badge"><Icon name={item.tool === 'dialog' ? 'sparkle' : 'shield'} size={12} /> {item.tool === 'dialog' ? 'Question' : 'Permission'}</span>
            <span className="chat-permission-title">{item.tool && item.tool !== 'dialog' ? `${item.tool}: ` : ''}{item.title}</span>
          </div>
          {item.description && item.description !== item.title && <div className="chat-permission-desc">{item.description}</div>}
          <ToolInput input={item.input} />
          {item.resolved ? (
            <div className="chat-permission-choice">
              <Icon name={item.option === '__cancel' || /^(deny|no|reject)/i.test(item.option || '') ? 'x' : 'check'} size={13} /> {item.resolved}
            </div>
          ) : (
            <div className="chat-permission-actions">
              {(item.options || []).map((opt) => (
                <button
                  key={opt.id}
                  type="button"
                  className={`btn btn-sm ${String(opt.kind || '').startsWith('allow') ? 'btn-accent' : 'btn-secondary'}`}
                  onClick={() => onAnswer(item.id, opt.id)}
                >
                  {opt.label}
                </button>
              ))}
            </div>
          )}
        </div>
      );
    case 'plan':
      return (
        <div className="chat-plan">
          <div className="chat-plan-head"><Icon name="list" size={14} /> Plan</div>
          {(item.entries || []).map((entry, i) => (
            <div key={i} className={`chat-plan-entry ${entry.status || ''}`}>
              <span className="chat-plan-box">{entry.status === 'completed' ? <Icon name="check" size={11} strokeWidth={2.6} /> : null}</span>
              <span>{entry.content}</span>
            </div>
          ))}
        </div>
      );
    case 'turn': {
      const bits = [];
      if (item.duration) bits.push(`${(item.duration / 1000).toFixed(1)}s`);
      if (typeof item.cost === 'number' && item.cost > 0) bits.push(`$${item.cost.toFixed(item.cost < 0.01 ? 4 : 2)}`);
      const stopped = ['cancelled', 'interrupted', 'aborted'].includes(item.stop);
      const failed = item.stop === 'error';
      if (item.stop && !stopped && !failed && !['end_turn', 'success'].includes(item.stop)) bits.push(String(item.stop).replace(/_/g, ' '));
      return (
        <div className={`chat-turn ${item.error || failed ? 'failed' : ''}`}>
          <span>{item.error ? `Turn failed: ${item.error}` : [stopped ? 'Stopped' : failed ? 'Ended with an error' : 'Done', ...bits].join(' · ')}</span>
        </div>
      );
    }
    case 'error':
      return <div className="chat-error">{item.text}</div>;
    case 'info':
      if (item.marker) {
        return (
          <div className="chat-handoff">
            <span><Icon name={item.marker === 'terminal' ? 'terminal' : 'sparkle'} size={12} /> {item.text}</span>
          </div>
        );
      }
      return <div className="chat-info">{item.text}</div>;
    case 'exit':
      return (
        <div className="chat-error">
          The agent stopped{item.code !== null && item.code !== undefined ? ` (exit code ${item.code})` : ''}.
          {item.text && <pre className="chat-tool-pre">{item.text}</pre>}
        </div>
      );
    default:
      return null;
  }
}

// --- Agent picker -------------------------------------------------------------

function AgentPicker({ onStart }) {
  const { callRpc, activeWorkspacePath, activeWorkspaceName } = useContext(WorkspaceContext);
  const [agents, setAgents] = useState(null);
  const [error, setError] = useState(null);
  const [busy, setBusy] = useState(null);

  useEffect(() => {
    callRpc('chat.agents').then((r) => setAgents(r.agents)).catch((e) => setError(e.message));
    // Once per picker: callRpc is a new function on every render.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  const start = async (agent) => {
    setBusy(agent.id);
    setError(null);
    try {
      const res = await callRpc('chat.start', { agent: agent.id, cwd: activeWorkspacePath || undefined });
      onStart(res.chat_id, agent);
    } catch (e) {
      setError(e.message);
      setBusy(null);
    }
  };

  return (
    <div className="chat-picker">
      <div className="chat-picker-inner">
        <div className="chat-hero-mark"><Icon name="sparkle" size={22} /></div>
        <h3>Which agent should we work with?</h3>
        <div className="chat-folder-chip" title={activeWorkspacePath || ''}>
          <Icon name="folder" size={13} /> {activeWorkspaceName || 'No folder'}
        </div>
        {!agents && !error && <div className="chat-info">Looking for agents…</div>}
        <div className="chat-picker-grid">
          {(agents || []).map((agent) => (
            <button
              key={agent.id}
              type="button"
              className="chat-agent-card"
              disabled={!agent.available || busy !== null}
              onClick={() => start(agent)}
              title={agent.path || `${agent.label} isn't installed on the server`}
              aria-label={`${agent.label}: ${agent.available ? 'start a chat' : 'not installed'}`}
            >
              <AgentAvatar agent={agent.id} size={36} />
              <span className="chat-agent-text">
                <span className="chat-agent-label">{agent.label}</span>
                <span className={`chat-agent-sub ${agent.available ? 'ok' : ''}`}>{busy === agent.id ? 'Starting…' : agent.available ? 'Ready' : 'Not installed'}</span>
              </span>
              <Icon name="chevronRight" size={16} className="chat-agent-go" />
            </button>
          ))}
        </div>
        {error && <div className="chat-error">{error}</div>}
      </div>
    </div>
  );
}

// --- Chat view ----------------------------------------------------------------

const SUGGESTIONS = [
  'Explain how this project is structured',
  'Review my uncommitted changes',
  'Find and fix a failing test',
  'Suggest improvements to the README',
];

function ChatView({ chatId, onReset }) {
  const { serverUrl, isMobile, callRpc, renderTerminal, releaseTerminal, sessions } = useContext(WorkspaceContext);
  // A handoff in flight ({ to }), one that needs confirming ({ to, busy }), or a failure ({ to, error }).
  const [handoff, setHandoff] = useState(null);
  const viewRef = useRef(null);
  const store = getChatStore(chatId, serverUrl);
  const { items, state, conn, error } = useSyncExternalStore(store.subscribe, store.getSnapshot);
  const [draft, setDraft] = useState('');
  const [atBottom, setAtBottom] = useState(true);
  const listRef = useRef(null);
  const stickRef = useRef(true);
  const inputRef = useRef(null);

  const status = state ? state.status : 'starting';
  const running = status === 'running' || status === 'waiting';
  const ready = conn === 'open' && status !== 'exited';

  useLayoutEffect(() => {
    const el = listRef.current;
    if (el && stickRef.current) el.scrollTop = el.scrollHeight;
  }, [items]);

  useEffect(() => {
    if (!error) return;
    const t = setTimeout(() => store.clearError(), 6000);
    return () => clearTimeout(t);
  }, [error, store]);

  const onScroll = () => {
    const el = listRef.current;
    if (!el) return;
    const bottom = el.scrollHeight - el.scrollTop - el.clientHeight < 60;
    stickRef.current = bottom;
    if (bottom !== atBottom) setAtBottom(bottom);
  };

  const scrollToBottom = () => {
    const el = listRef.current;
    if (!el) return;
    stickRef.current = true;
    el.scrollTo({ top: el.scrollHeight, behavior: 'smooth' });
  };

  const send = () => {
    const text = draft.trim();
    if (!text || !ready) return;
    if (store.send({ type: 'prompt', text: draft })) {
      setDraft('');
      stickRef.current = true;
    }
  };

  const onKeyDown = (e) => {
    if (e.key === 'Enter' && !e.shiftKey && !e.nativeEvent.isComposing && !isMobile) {
      e.preventDefault();
      send();
    } else if (e.key === 'Escape' && running) {
      store.send({ type: 'interrupt' });
    }
  };

  useLayoutEffect(() => {
    const el = inputRef.current;
    if (!el) return;
    el.style.height = 'auto';
    el.style.height = `${Math.min(el.scrollHeight, 240)}px`;
  }, [draft]);

  const answer = (id, option) => store.send({ type: 'answer', id, option });
  const modes = (state && state.modes) || [];
  const view = state ? state.view || 'chat' : 'chat';
  const ptyId = state && state.pty_id;
  const terminalGone = view === 'terminal' && ptyId && sessions && !sessions.some((s) => s.pty_id === ptyId && !s.exited);

  const switchTo = async (to, force = false) => {
    if (handoff && !handoff.error && !handoff.busy) return;
    if (to === view) return;
    const leaving = ptyId;
    setHandoff({ to });
    try {
      const el = viewRef.current;
      // A first guess at the terminal's size; it fits itself once shown.
      const cols = el ? Math.max(40, Math.floor(el.clientWidth / 8)) : undefined;
      const rows = el ? Math.max(10, Math.floor((el.clientHeight - 40) / 17)) : undefined;
      await callRpc('chat.switch', { chat_id: chatId, to, force, cols, rows });
      if (to === 'chat' && leaving) releaseTerminal(leaving);
      setHandoff(null);
      stickRef.current = true;
    } catch (e) {
      const message = e.message || String(e);
      if (message.startsWith('busy')) setHandoff({ to, busy: message.replace(/^busy:\s*/, '') });
      else setHandoff({ to, error: message });
    }
  };
  const switchRef = useRef(switchTo);
  switchRef.current = switchTo;

  // Ctrl+` flips between the two (captured before the terminal sees it).
  useEffect(() => {
    const el = viewRef.current;
    if (!el) return;
    const onKey = (e) => {
      if (e.ctrlKey && !e.metaKey && !e.altKey && (e.key === '`' || e.code === 'Backquote')) {
        e.preventDefault();
        e.stopPropagation();
        const current = store.getSnapshot().state;
        if (!current || current.view === 'switching' || current.status === 'exited') return;
        switchRef.current(current.view === 'terminal' ? 'chat' : 'terminal');
      }
    };
    el.addEventListener('keydown', onKey, true);
    return () => el.removeEventListener('keydown', onKey, true);
  }, [store, conn]);

  if (conn === 'gone' || conn === 'ended') {
    return (
      <div className="chat-picker">
        <div className="chat-picker-inner">
          <div className="chat-hero-mark muted"><Icon name="sparkle" size={22} /></div>
          <h3>{conn === 'gone' ? 'This chat is no longer on the server' : 'This chat was ended'}</h3>
          <p className="chat-picker-sub">{conn === 'gone' ? 'The server restarted or the chat was closed.' : 'It was ended from another tab or device.'}</p>
          <button type="button" className="btn btn-accent" onClick={onReset}>Start a new chat</button>
        </div>
      </div>
    );
  }

  const canSwitch = conn === 'open' && status !== 'exited' && view !== 'switching' && !(handoff && !handoff.error && !handoff.busy);
  const agentLabel = state?.agent_label || 'the agent';
  const empty = items.length === 0;
  const liveStatus = conn === 'open' ? status : 'offline';

  const composer = (
    <div className="chat-composer-wrap">
      {!atBottom && !empty && (
        <button type="button" className="chat-jump" onClick={scrollToBottom} aria-label="Scroll to the latest message">
          <Icon name="arrowDown" size={16} />
        </button>
      )}
      <div className={`chat-composer ${status === 'exited' ? 'disabled' : ''}`} onClick={() => inputRef.current?.focus()}>
        <textarea
          ref={inputRef}
          rows={1}
          value={draft}
          placeholder={status === 'exited' ? 'The agent has stopped' : view === 'switching' ? 'Switching…' : running ? 'Queue a follow-up…' : `Message ${state?.agent_label || 'the agent'}…`}
          disabled={status === 'exited' || view !== 'chat'}
          onChange={(e) => setDraft(e.target.value)}
          onKeyDown={onKeyDown}
        />
        <div className="chat-composer-bar">
          {modes.length > 0 && (
            <label className="chat-mode-pill" title="Permission mode" onClick={(e) => e.stopPropagation()}>
              <Icon name="shield" size={13} />
              <select
                value={state?.mode || ''}
                disabled={!ready}
                onChange={(e) => store.send({ type: 'mode', mode: e.target.value })}
              >
                {!state?.mode && <option value="">Mode</option>}
                {modes.map((m) => <option key={m.id} value={m.id} title={m.description || ''}>{m.name}</option>)}
              </select>
              <Icon name="chevronDown" size={12} />
            </label>
          )}
          {state?.model && <span className="chat-model-pill" title="Model">{state.model}</span>}
          <span className="chat-composer-spacer" />
          {running && (
            <button type="button" className="chat-round-btn chat-stop" onClick={(e) => { e.stopPropagation(); store.send({ type: 'interrupt' }); }} title="Stop (Esc)" aria-label="Stop">
              <Icon name="stop" size={14} />
            </button>
          )}
          {(!running || draft.trim()) && (
            <button
              type="button"
              className="chat-round-btn chat-send"
              onClick={(e) => { e.stopPropagation(); send(); }}
              disabled={!ready || view !== 'chat' || !draft.trim()}
              aria-label="Send"
              title="Send (Enter)"
            >
              <Icon name="arrowUp" size={17} strokeWidth={2.2} />
            </button>
          )}
        </div>
      </div>
      {!isMobile && <div className="chat-composer-hint">Enter to send · Shift+Enter for a new line · Esc to stop · Ctrl+` for the terminal</div>}
    </div>
  );

  return (
    <div className="chat-view" ref={viewRef}>
      <div className="chat-header">
        <AgentAvatar agent={state?.agent} size={24} />
        <div className="chat-header-text">
          <span className="chat-header-agent">{state?.agent_label || 'Agent'}</span>
          <span className={`chat-status chat-status-${liveStatus}`}>
            <i />{conn === 'open' ? STATUS_LABEL[status] || status : 'Reconnecting…'}
          </span>
        </div>
        <span className="chat-header-spacer" />
        <div className="chat-view-toggle" role="tablist" aria-label="Show the conversation as" title="Switch view (Ctrl+`)">
          {[['chat', 'sparkle', 'Chat'], ['terminal', 'terminal', 'Terminal']].map(([id, icon, label]) => (
            <button
              key={id}
              type="button"
              role="tab"
              aria-selected={view === id}
              className={view === id || (view === 'switching' && handoff?.to === id) ? 'active' : ''}
              disabled={!canSwitch || view === id}
              onClick={() => switchTo(id)}
            >
              <Icon name={icon} size={13} /> <span>{label}</span>
            </button>
          ))}
        </div>
      </div>

      {(view === 'switching' || (handoff && !handoff.error && !handoff.busy)) && (
        <div className="chat-handoff-bar">
          <span className="chat-dots"><i /><i /><i /></span>
          {(handoff?.to || 'terminal') === 'terminal' ? 'Handing off to the terminal…' : 'Bringing the conversation back…'}
        </div>
      )}
      {handoff?.busy && (
        <div className="chat-handoff-bar chat-handoff-ask">
          <span>{handoff.busy}.</span>
          <button type="button" className="btn btn-sm btn-accent" onClick={() => switchTo(handoff.to, true)}>Stop and switch</button>
          <button type="button" className="btn btn-sm btn-secondary" onClick={() => setHandoff(null)}>Cancel</button>
        </div>
      )}
      {handoff?.error && (
        <div className="chat-handoff-bar chat-handoff-error" onClick={() => setHandoff(null)}>
          {handoff.error}
        </div>
      )}

      {view === 'terminal' && ptyId ? (
        <div className="chat-terminal">
          {terminalGone && (
            <div className="chat-handoff-bar chat-handoff-ask">
              <span>{state?.agent_label || 'The agent'} has left the terminal.</span>
              <button type="button" className="btn btn-sm btn-accent" onClick={() => switchTo('chat')}>Back to chat</button>
            </div>
          )}
          <div className="chat-terminal-body">{renderTerminal(ptyId)}</div>
        </div>
      ) : empty ? (
        <div className="chat-landing">
          <div className="chat-landing-inner">
            <AgentAvatar agent={state?.agent} size={44} />
            <h2>{status === 'starting' ? `Starting ${agentLabel}…` : `What should ${agentLabel} work on?`}</h2>
            {state?.cwd && <div className="chat-folder-chip" title={state.cwd}><Icon name="folder" size={13} /> {state.cwd}</div>}
            {error && <div className="chat-toast" onClick={() => store.clearError()}>{error.text}</div>}
            {composer}
            <div className="chat-suggestions">
              {SUGGESTIONS.map((text) => (
                <button key={text} type="button" className="chat-suggestion" disabled={!ready} onClick={() => { setDraft(text); inputRef.current?.focus(); }}>
                  {text}
                </button>
              ))}
            </div>
          </div>
        </div>
      ) : (
        <>
          <div className="chat-list" ref={listRef} onScroll={onScroll}>
            <div className="chat-thread">
              {items.map((item, i) => {
                const prev = items[i - 1];
                const lead = ASSISTANT_KINDS.has(item.kind) && (!prev || !ASSISTANT_KINDS.has(prev.kind));
                return <ChatItem key={item.key} item={item} onAnswer={answer} lead={lead} agent={state?.agent} />;
              })}
              {status === 'running' && (
                <div className="chat-a chat-working">
                  <span className="chat-dots"><i /><i /><i /></span>
                  <span className="chat-working-label">Working</span>
                </div>
              )}
            </div>
          </div>

          {error && <div className="chat-toast" onClick={() => store.clearError()}>{error.text}</div>}
          {composer}
        </>
      )}
    </div>
  );
}

export default function ChatTab({ tab }) {
  const { updateTab: onUpdateTab } = useContext(WorkspaceContext);
  const chatId = tab.data.chatId;
  if (!chatId) {
    return (
      <AgentPicker
        onStart={(id, agent) => onUpdateTab(tab, { title: agent.label, data: { chatId: id, agent: agent.id } })}
      />
    );
  }
  return <ChatView key={chatId} chatId={chatId} onReset={() => onUpdateTab(tab, { title: 'Agent Chat', data: { chatId: null } })} />;
}
