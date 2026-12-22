import React, { useState, useEffect, useRef, useContext } from 'react';
import { createTerminalSession, shortPtyId, wsBaseUrl } from './terminalSession';
import FolderPicker from './FolderPicker';
import { Icon, GhostLogo } from './icons';
import { TAB_ICON } from './tabIcons';
import ChatTab from './ChatTab';
import { AGENT_ICON, dropChatStore } from './chatSession';
import { WorkspaceContext } from './workspaceContext';
import { hasPushSubscription, reportUnauthorized, setAppBadge, showLocalNotification } from './security';

// --- Workspace Layout tree node representation ---
class LayoutNode {
  constructor(type, id) {
    this.type = type; // 'leaf', 'hsplit', 'vsplit'
    this.id = id;
    this.ratio = 0.5;
    this.left = null;
    this.right = null;
    this.tabs = [];
    this.activeTabIndex = 0;
  }
}

// --- Serialization & Deserialization Helpers ---
let nextNodeId = 1;

function serializeNode(node) {
  if (!node) return null;
  if (node.type === 'leaf') {
    return {
      id: node.id,
      type: node.type,
      tabs: node.tabs,
      activeTabIndex: node.activeTabIndex
    };
  }
  return {
    id: node.id,
    type: node.type,
    ratio: node.ratio,
    left: serializeNode(node.left),
    right: serializeNode(node.right)
  };
}

function deserializeNode(obj) {
  if (!obj) return null;
  const node = new LayoutNode(obj.type, obj.id);
  node.ratio = obj.ratio;
  node.left = deserializeNode(obj.left);
  node.right = deserializeNode(obj.right);

  if (obj.type === 'leaf') {
    if (obj.tabs) {
      node.tabs = obj.tabs;
      node.activeTabIndex = obj.activeTabIndex || 0;
    } else {
      node.tabs = [];
      if (obj.ptyId) {
        node.tabs.push({
          id: nextNodeId++,
          type: 'terminal',
          title: `Terminal (${shortPtyId(obj.ptyId)})`,
          data: { ptyId: obj.ptyId }
        });
      } else {
        node.tabs.push({
          id: nextNodeId++,
          type: 'terminal',
          title: 'Terminal (New)',
          data: { ptyId: null }
        });
      }
      node.activeTabIndex = 0;
    }
  }

  if (obj.id >= nextNodeId) {
    nextNodeId = obj.id + 1;
  }

  return node;
}

function findNodeById(node, id) {
  if (!node) return null;
  if (node.id === id) return node;
  if (node.type !== 'leaf') {
    const left = findNodeById(node.left, id);
    if (left) return left;
    return findNodeById(node.right, id);
  }
  return null;
}

function findParentNode(root, id) {
  if (!root || root.type === 'leaf') return null;
  if ((root.left && root.left.id === id) || (root.right && root.right.id === id)) {
    return root;
  }
  const left = findParentNode(root.left, id);
  if (left) return left;
  return findParentNode(root.right, id);
}

function getAllLeaves(node, list = []) {
  if (!node) return list;
  if (node.type === 'leaf') {
    list.push(node);
  } else {
    getAllLeaves(node.left, list);
    getAllLeaves(node.right, list);
  }
  return list;
}

// Global Terminal Instances Registry
const activeTerminals = {};

// Convert a single character or escape sequence with sticky CTRL / ALT modifiers
function applyTerminalModifiers(data, ctrl, alt) {
  let out = data;
  if (ctrl) {
    if (out.length === 1) {
      const code = out.charCodeAt(0);
      if (code >= 64 && code <= 95) {
        out = String.fromCharCode(code - 64);
      } else if (code >= 97 && code <= 122) {
        out = String.fromCharCode(code - 96);
      } else if (out === ' ') {
        out = '\x00';
      } else if (out === '/') {
        out = '\x1f';
      } else if (out === '-') {
        out = '\x1f';
      }
    } else if (out === '\x1b[A') {
      out = '\x1b[1;5A';
    } else if (out === '\x1b[B') {
      out = '\x1b[1;5B';
    } else if (out === '\x1b[C') {
      out = '\x1b[1;5C';
    } else if (out === '\x1b[D') {
      out = '\x1b[1;5D';
    }
  }
  if (alt && out.length > 0) {
    out = '\x1b' + out;
  }
  return out;
}

const EXTRA_SPECIAL_KEYS = [
  { label: '/', value: '/' },
  { label: '-', value: '-' },
  { label: '|', value: '|' },
  { label: '~', value: '~' },
  { label: '_', value: '_' },
  { label: 'HOME', value: '\x1b[H', wide: true },
  { label: 'END', value: '\x1b[F', wide: true },
  { label: 'PGUP', value: '\x1b[5~', wide: true },
  { label: 'PGDN', value: '\x1b[6~', wide: true },
  { label: '$', value: '$' },
  { label: '&', value: '&' },
  { label: '*', value: '*' },
  { label: ';', value: ';' },
  { label: ':', value: ':' },
  { label: "'", value: "'" },
  { label: '"', value: '"' },
  { label: '`', value: '`' },
  { label: '\\', value: '\\' },
  { label: '(', value: '(' },
  { label: ')', value: ')' },
  { label: '[', value: '[' },
  { label: ']', value: ']' },
  { label: '{', value: '{' },
  { label: '}', value: '}' },
  { label: '<', value: '<' },
  { label: '>', value: '>' },
  { label: '=', value: '=' },
  { label: '+', value: '+' },
  { label: '!', value: '!' },
  { label: '?', value: '?' },
  { label: '#', value: '#' },
  { label: '@', value: '@' },
  { label: '%', value: '%' },
  { label: '^', value: '^' },
];

// --- Workspace State Context ---

// --- Component: Terminal Tab ---
function TerminalTab({ ptyId }) {
  const containerRef = useRef(null);
  const { serverUrl, onPtyEvent, isMobile } = useContext(WorkspaceContext);
  const [ctrlActive, setCtrlActive] = useState(false);
  const [altActive, setAltActive] = useState(false);
  const [symbolsOpen, setSymbolsOpen] = useState(true);
  const [barVisible, setBarVisible] = useState(() => Boolean(isMobile));
  const modifiersRef = useRef({ ctrl: false, alt: false });
  const resetModifiersRef = useRef(() => {});

  useEffect(() => {
    modifiersRef.current = { ctrl: ctrlActive, alt: altActive };
  }, [ctrlActive, altActive]);

  useEffect(() => {
    resetModifiersRef.current = () => {
      modifiersRef.current = { ctrl: false, alt: false };
      setCtrlActive(false);
      setAltActive(false);
    };
  }, []);

  useEffect(() => {
    if (isMobile) {
      setBarVisible(true);
    }
  }, [isMobile]);

  useEffect(() => {
    if (!ptyId) return;

    let session = activeTerminals[ptyId];
    if (!session) {
      session = createTerminalSession({ ptyId, serverUrl, onPtyEvent });
      activeTerminals[ptyId] = session;
    }

    session.onPtyEvent = onPtyEvent;
    session.transformInput = (data) => {
      const { ctrl, alt } = modifiersRef.current;
      if (!ctrl && !alt) return data;
      const out = applyTerminalModifiers(data, ctrl, alt);
      resetModifiersRef.current();
      return out;
    };

    const container = containerRef.current;
    let resizeObserver = null;
    if (container) {
      session.mount(container);
      resizeObserver = new ResizeObserver(() => session.fit());
      resizeObserver.observe(container);
    }

    return () => {
      if (container && session.container.parentNode === container) {
        container.removeChild(session.container);
      }
      if (resizeObserver) {
        resizeObserver.disconnect();
      }
    };
  }, [ptyId, serverUrl]);

  // Refit terminal when extra keys bar visibility changes
  useEffect(() => {
    const session = ptyId ? activeTerminals[ptyId] : null;
    if (!session) return;
    const raf = requestAnimationFrame(() => session.fit());
    return () => cancelAnimationFrame(raf);
  }, [barVisible, symbolsOpen, ptyId]);

  const sendKey = (e, rawValue) => {
    e.preventDefault();
    e.stopPropagation();
    const session = ptyId ? activeTerminals[ptyId] : null;
    if (!session) return;
    const { ctrl, alt } = modifiersRef.current;
    const payload = (ctrl || alt) ? applyTerminalModifiers(rawValue, ctrl, alt) : rawValue;
    if (ctrl || alt) {
      resetModifiersRef.current();
    }
    session.sendRaw(payload);
    session.term.focus();
  };

  const toggleModifier = (e, mod) => {
    e.preventDefault();
    e.stopPropagation();
    if (mod === 'ctrl') {
      setCtrlActive(prev => !prev);
    } else {
      setAltActive(prev => !prev);
    }
    const session = ptyId ? activeTerminals[ptyId] : null;
    if (session) session.term.focus();
  };

  if (!ptyId) {
    return (
      <div className="sessions-placeholder">
        Spawning terminal session...
      </div>
    );
  }

  return (
    <div className="terminal-wrapper">
      <div ref={containerRef} className="terminal-viewport" />
      {barVisible ? (
        <div className="termux-keys-bar" role="toolbar" aria-label="Terminal extra keys">
          {symbolsOpen && (
            <div className="termux-keys-row termux-keys-scroll">
              {EXTRA_SPECIAL_KEYS.map((key) => (
                <button
                  key={key.label}
                  type="button"
                  className={`termux-key ${key.wide ? 'termux-key-wide' : ''}`}
                  onPointerDown={(e) => sendKey(e, key.value)}
                >
                  {key.label}
                </button>
              ))}
            </div>
          )}
          <div className="termux-keys-row termux-keys-primary">
            <button type="button" className="termux-key" onPointerDown={(e) => sendKey(e, '\x1b')}>ESC</button>
            <button type="button" className="termux-key" onPointerDown={(e) => sendKey(e, '\t')}>TAB</button>
            <button
              type="button"
              className={`termux-key termux-key-mod ${ctrlActive ? 'active' : ''}`}
              aria-pressed={ctrlActive}
              onPointerDown={(e) => toggleModifier(e, 'ctrl')}
            >
              CTRL
            </button>
            <button
              type="button"
              className={`termux-key termux-key-mod ${altActive ? 'active' : ''}`}
              aria-pressed={altActive}
              onPointerDown={(e) => toggleModifier(e, 'alt')}
            >
              ALT
            </button>
            <button type="button" className="termux-key termux-key-arrow" aria-label="Left arrow" onPointerDown={(e) => sendKey(e, '\x1b[D')}>←</button>
            <button type="button" className="termux-key termux-key-arrow" aria-label="Down arrow" onPointerDown={(e) => sendKey(e, '\x1b[B')}>↓</button>
            <button type="button" className="termux-key termux-key-arrow" aria-label="Up arrow" onPointerDown={(e) => sendKey(e, '\x1b[A')}>↑</button>
            <button type="button" className="termux-key termux-key-arrow" aria-label="Right arrow" onPointerDown={(e) => sendKey(e, '\x1b[C')}>→</button>
            <button
              type="button"
              className={`termux-key termux-key-toggle ${symbolsOpen ? 'active' : ''}`}
              title={symbolsOpen ? 'Hide special symbols' : 'Show special symbols'}
              aria-label="Toggle special symbols row"
              onPointerDown={(e) => {
                e.preventDefault();
                e.stopPropagation();
                setSymbolsOpen(prev => !prev);
                const session = activeTerminals[ptyId];
                if (session) session.term.focus();
              }}
            >
              {symbolsOpen ? '▾' : 'SYM'}
            </button>
            {!isMobile && (
              <button
                type="button"
                className="termux-key termux-key-dismiss"
                title="Hide keys toolbar"
                aria-label="Hide keys toolbar"
                onPointerDown={(e) => {
                  e.preventDefault();
                  e.stopPropagation();
                  setBarVisible(false);
                }}
              >
                ×
              </button>
            )}
          </div>
        </div>
      ) : (
        <button
          type="button"
          className="termux-keys-fab"
          title="Show extra keys toolbar"
          onClick={() => setBarVisible(true)}
        >
          ⌨ Keys
        </button>
      )}
    </div>
  );
}

// --- Component: Editor Tab ---
function EditorTab({ tab }) {
  const [content, setContent] = useState(tab.data.content || '');
  const textareaRef = useRef(null);
  const lineNumbersRef = useRef(null);
  const { callRpc, saveLayout } = useContext(WorkspaceContext);

  useEffect(() => {
    setContent(tab.data.content || '');
  }, [tab.data.path, tab.data.content]);

  const handleScroll = () => {
    if (lineNumbersRef.current && textareaRef.current) {
      lineNumbersRef.current.scrollTop = textareaRef.current.scrollTop;
    }
  };

  const handleInput = (e) => {
    const val = e.target.value;
    setContent(val);
    tab.data.content = val;
    saveLayout();
  };

  const handleKeyDown = (e) => {
    if (e.key === 'Tab') {
      e.preventDefault();
      const textarea = textareaRef.current;
      const start = textarea.selectionStart;
      const end = textarea.selectionEnd;
      const val = textarea.value;
      const newVal = val.substring(0, start) + "    " + val.substring(end);
      textarea.value = newVal;
      textarea.selectionStart = textarea.selectionEnd = start + 4;
      setContent(newVal);
      tab.data.content = newVal;
      saveLayout();
    }
  };

  const handleSave = async () => {
    try {
      await callRpc('fs.write_file', { path: tab.data.path, content });
      tab.data.originalContent = content;
      saveLayout();
      alert("File saved successfully!");
    } catch (err) {
      alert("Failed to save file: " + err.message);
    }
  };

  const lines = content.split('\n');

  return (
    <div className="editor-wrapper" style={{ display: 'flex', flexDirection: 'column', width: '100%', height: '100%' }}>
      <div className="editor-main" style={{ display: 'flex', flex: 1, overflow: 'hidden' }}>
        <div ref={lineNumbersRef} className="editor-line-numbers" style={{ overflow: 'hidden' }}>
          {lines.map((_, i) => <div key={i}>{i + 1}</div>)}
        </div>
        <textarea
          ref={textareaRef}
          className="editor-textarea"
          spellCheck={false}
          value={content}
          onScroll={handleScroll}
          onChange={handleInput}
          onKeyDown={handleKeyDown}
        />
      </div>
      <div className="editor-footer" style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center', padding: '6px 12px', borderTop: '1px solid var(--border)' }}>
        <span className="editor-file-path" style={{ fontSize: '11px', color: 'var(--muted-foreground)', fontFamily: 'var(--font-mono)' }}>{tab.data.path}</span>
        <div className="editor-footer-actions">
          <button className="btn btn-primary btn-sm" onClick={handleSave}>Save</button>
        </div>
      </div>
    </div>
  );
}

// --- Component: Diff Tab ---
function DiffTab({ tab }) {
  const lines = (tab.data.diff || '').split('\n');

  return (
    <div className="diff-wrapper pre-scrollable" style={{ width: '100%', height: '100%', overflow: 'auto', padding: '12px' }}>
      <pre className="diff-content-view" style={{ fontFamily: 'var(--font-mono)', fontSize: '12px', lineHeight: '1.4' }}>
        {lines.map((line, idx) => {
          let className = 'diff-line';
          if (line.startsWith('+') && !line.startsWith('+++')) {
            className += ' diff-line-add';
          } else if (line.startsWith('-') && !line.startsWith('---')) {
            className += ' diff-line-del';
          } else if (line.startsWith('@@') || line.startsWith('diff') || line.startsWith('index')) {
            className += ' diff-line-meta';
          }
          return <span key={idx} className={className} style={{ display: 'block' }}>{line}</span>;
        })}
      </pre>
    </div>
  );
}

// --- Component: Browser Tab ---
function BrowserTab({ tab }) {
  const [urlInput, setUrlInput] = useState(tab.data.url || 'https://google.com');
  const [iframeSrc, setIframeSrc] = useState(tab.data.url || 'https://google.com');
  const { saveLayout } = useContext(WorkspaceContext);

  const navigate = () => {
    let url = urlInput.trim();
    if (url) {
      if (!url.startsWith('http://') && !url.startsWith('https://')) {
        url = 'https://' + url;
      }
      setUrlInput(url);
      setIframeSrc(url);
      tab.data.url = url;
      saveLayout();
    }
  };

  const handleKeyDown = (e) => {
    if (e.key === 'Enter') {
      navigate();
    }
  };

  return (
    <div className="browser-wrapper" style={{ display: 'flex', flexDirection: 'column', width: '100%', height: '100%' }}>
      <div className="browser-navbar" style={{ display: 'flex', padding: '6px', gap: '6px', backgroundColor: 'var(--secondary)', borderBottom: '1px solid var(--border)' }}>
        <input
          className="browser-url-input"
          type="text"
          value={urlInput}
          onChange={(e) => setUrlInput(e.target.value)}
          onKeyDown={handleKeyDown}
          style={{ flex: 1, padding: '4px 8px', borderRadius: '4px', border: '1px solid var(--border)', backgroundColor: 'var(--background)', color: 'var(--foreground)' }}
        />
        <button className="btn btn-secondary btn-sm" onClick={navigate}>Go</button>
      </div>
      <iframe className="browser-iframe" src={iframeSrc} title="Web View" style={{ flex: 1, border: 'none', backgroundColor: '#fff' }} />
    </div>
  );
}

// --- Component: Recursive File Tree Node ---
function FileTreeNode({ entry, depth, expandedPaths, toggleExpanded, onOpenFile, onDelete, onRename, onCreateFile, onCreateFolder }) {
  const isExpanded = expandedPaths.has(entry.path);
  const [children, setChildren] = useState([]);
  const [loading, setLoading] = useState(false);
  const { callRpc } = useContext(WorkspaceContext);

  useEffect(() => {
    if (entry.is_dir && isExpanded) {
      let active = true;
      setLoading(true);
      callRpc('fs.list_dir', { path: entry.path })
        .then(res => {
          if (!active) return;
          const sorted = (res.entries || []).filter(e => e.name !== '.git' && e.name !== '.DS_Store' && e.name !== 'target');
          sorted.sort((a, b) => {
            if (a.is_dir && !b.is_dir) return -1;
            if (!a.is_dir && b.is_dir) return 1;
            return a.name.localeCompare(b.name);
          });
          setChildren(sorted);
        })
        .catch(err => console.error("List dir failed", err))
        .finally(() => {
          if (active) setLoading(false);
        });
      return () => { active = false; };
    }
  }, [entry.path, isExpanded, callRpc]);

  const handleRowClick = (e) => {
    if (entry.is_dir) {
      toggleExpanded(entry.path);
    } else {
      onOpenFile(entry.path);
    }
  };

  const icon = entry.is_dir
    ? <><Icon name="chevronRight" size={12} className={`tree-chevron ${isExpanded ? 'open' : ''}`} /><Icon name="folder" size={14} className="tree-folder" /></>
    : <Icon name="file" size={14} className="tree-file" />;

  return (
    <div className="tree-node">
      <div className="tree-row" style={{ paddingLeft: `${depth * 14 + 8}px` }} onClick={handleRowClick}>
        <div className="tree-label">
          <span className="tree-icon">{icon}</span>
          <span>{entry.name}</span>
        </div>
        <div className="tree-actions">
          {entry.is_dir ? (
            <>
              <button className="tree-action-btn" title="New File" onClick={(e) => { e.stopPropagation(); onCreateFile(entry.path); }}><Icon name="filePlus" size={13} /></button>
              <button className="tree-action-btn" title="New Folder" onClick={(e) => { e.stopPropagation(); onCreateFolder(entry.path); }}><Icon name="folderPlus" size={13} /></button>
            </>
          ) : (
            <button className="tree-action-btn" title="Edit File" onClick={(e) => { e.stopPropagation(); onOpenFile(entry.path); }}><Icon name="pencil" size={12} /></button>
          )}
          <button className="tree-action-btn" title="Rename" onClick={(e) => { e.stopPropagation(); onRename(entry.path, entry.name); }}><Icon name="pencil" size={12} /></button>
          <button className="tree-action-btn tree-action-delete" title="Delete" onClick={(e) => { e.stopPropagation(); onDelete(entry.path, entry.is_dir); }}><Icon name="trash" size={12} /></button>
        </div>
      </div>
      {entry.is_dir && isExpanded && (
        <div className="tree-children">
          {loading && <div style={{ paddingLeft: `${(depth + 1) * 14 + 8}px`, color: 'var(--muted-foreground)', fontSize: '11px', padding: '4px' }}>Loading...</div>}
          {!loading && children.map(child => (
            <FileTreeNode
              key={child.path}
              entry={child}
              depth={depth + 1}
              expandedPaths={expandedPaths}
              toggleExpanded={toggleExpanded}
              onOpenFile={onOpenFile}
              onDelete={onDelete}
              onRename={onRename}
              onCreateFile={onCreateFile}
              onCreateFolder={onCreateFolder}
            />
          ))}
        </div>
      )}
    </div>
  );
}

// --- Component: Explorer Tab (and Sidebar Pane) ---
function ExplorerTab({ onOpenFile }) {
  const { callRpc, activeWorkspacePath, activeWorkspaceName } = useContext(WorkspaceContext);
  const [expandedPaths, setExpandedPaths] = useState(new Set([activeWorkspacePath || '.']));
  const [refreshKey, setRefreshKey] = useState(0);

  useEffect(() => {
    setExpandedPaths(new Set([activeWorkspacePath || '.']));
  }, [activeWorkspacePath]);

  const toggleExpanded = (path) => {
    setExpandedPaths(prev => {
      const next = new Set(prev);
      if (next.has(path)) {
        next.delete(path);
      } else {
        next.add(path);
      }
      return next;
    });
  };

  const handleRefresh = () => {
    setRefreshKey(prev => prev + 1);
  };

  const handleCreateFile = async (parentPath) => {
    const name = prompt("Enter file name:");
    if (!name) return;
    const fullPath = (parentPath === '.' || !parentPath) ? name : `${parentPath}/${name}`;
    try {
      await callRpc('fs.create_file', { path: fullPath });
      handleRefresh();
    } catch (err) {
      alert("Failed to create file: " + err.message);
    }
  };

  const handleCreateFolder = async (parentPath) => {
    const name = prompt("Enter folder name:");
    if (!name) return;
    const fullPath = (parentPath === '.' || !parentPath) ? name : `${parentPath}/${name}`;
    try {
      await callRpc('fs.create_dir', { path: fullPath });
      handleRefresh();
    } catch (err) {
      alert("Failed to create directory: " + err.message);
    }
  };

  const handleRename = async (oldPath, oldName) => {
    const newName = prompt("Rename entry to:", oldName);
    if (!newName || newName === oldName) return;
    const parts = oldPath.split('/');
    parts.pop();
    parts.push(newName);
    const newPath = parts.join('/');
    try {
      await callRpc('fs.rename', { src: oldPath, dst: newPath });
      handleRefresh();
    } catch (err) {
      alert("Failed to rename: " + err.message);
    }
  };

  const handleDelete = async (path, isDir) => {
    if (!confirm(`Are you sure you want to delete ${path}?`)) return;
    try {
      await callRpc('fs.delete', { path, recursive: isDir });
      handleRefresh();
    } catch (err) {
      alert("Failed to delete: " + err.message);
    }
  };

  const rootPath = activeWorkspacePath || '.';

  return (
    <div className="panel-explorer-wrapper" style={{ display: 'flex', flexDirection: 'column', width: '100%', height: '100%' }}>
      <div className="panel-explorer-header">
        <span>Files</span>
        <div className="explorer-actions">
          <button className="action-btn" title="New File" onClick={() => handleCreateFile(rootPath)}><Icon name="filePlus" size={14} /></button>
          <button className="action-btn" title="New Folder" onClick={() => handleCreateFolder(rootPath)}><Icon name="folderPlus" size={14} /></button>
          <button className="action-btn" title="Refresh" onClick={handleRefresh}><Icon name="refresh" size={14} /></button>
        </div>
      </div>
      <div className="file-tree" style={{ flex: 1, overflow: 'auto' }}>
        <FileTreeNode
          key={refreshKey + '-' + rootPath}
          entry={{ name: activeWorkspaceName, path: rootPath, is_dir: true }}
          depth={0}
          expandedPaths={expandedPaths}
          toggleExpanded={toggleExpanded}
          onOpenFile={onOpenFile}
          onDelete={handleDelete}
          onRename={handleRename}
          onCreateFile={handleCreateFile}
          onCreateFolder={handleCreateFolder}
        />
      </div>
    </div>
  );
}

// --- Component: Git Tab ---
function GitTab() {
  const [gitStatus, setGitStatus] = useState(null);
  const [commitMsg, setCommitMsg] = useState('');
  const [pushing, setPushing] = useState(false);
  const { callRpc, isConnected, openGitDiff, activeWorkspacePath } = useContext(WorkspaceContext);

  const loadStatus = async () => {
    if (!isConnected) return;
    try {
      const res = await callRpc('git.status', { cwd: activeWorkspacePath || '.' });
      setGitStatus(res);
    } catch (err) {
      setGitStatus({ error: err.message });
    }
  };

  useEffect(() => {
    loadStatus();
  }, [isConnected, activeWorkspacePath]);

  const handleStageFile = async (path) => {
    try {
      await callRpc('git.add', { cwd: activeWorkspacePath || '.', path });
      loadStatus();
    } catch (err) {
      alert(err.message);
    }
  };

  const handleStageAll = async () => {
    try {
      await callRpc('git.add', { cwd: activeWorkspacePath || '.', path: '.' });
      loadStatus();
    } catch (err) {
      alert(err.message);
    }
  };

  const handleCommit = async () => {
    const msg = commitMsg.trim();
    if (!msg) {
      alert("Please enter a commit message.");
      return;
    }
    try {
      await callRpc('git.commit', { cwd: activeWorkspacePath || '.', message: msg });
      setCommitMsg('');
      loadStatus();
      alert("Committed successfully!");
    } catch (err) {
      alert("Commit failed: " + err.message);
    }
  };

  const handlePush = async () => {
    try {
      setPushing(true);
      await callRpc('git.push', { cwd: activeWorkspacePath || '.' });
      alert("Pushed successfully!");
    } catch (err) {
      alert("Push failed: " + err.message);
    } finally {
      setPushing(false);
      loadStatus();
    }
  };

  if (!gitStatus) {
    return <div className="sessions-placeholder">Loading git status...</div>;
  }

  if (gitStatus.error) {
    return (
      <div className="panel-git-wrapper">
        <div className="panel-git-header">
          <span className="git-branch-title">Git: <strong>None</strong></span>
          <button className="action-btn" title="Refresh" aria-label="Refresh" onClick={loadStatus}><Icon name="refresh" size={14} /></button>
        </div>
        <div className="sessions-placeholder">{gitStatus.error}</div>
      </div>
    );
  }

  const files = gitStatus.files || [];

  return (
    <div className="panel-git-wrapper" style={{ display: 'flex', flexDirection: 'column', width: '100%', height: '100%' }}>
      <div className="panel-git-header">
        <span className="git-branch-title">Git: <strong>{gitStatus.branch || 'no branch'}</strong></span>
        <button className="action-btn" title="Refresh" aria-label="Refresh" onClick={loadStatus}><Icon name="refresh" size={14} /></button>
      </div>
      <div className="panel-git-changes-view" style={{ flex: 1, display: 'flex', flexDirection: 'column', overflow: 'hidden' }}>
        <div className="git-section-title" style={{ display: 'flex', justifyContent: 'space-between', padding: '4px 8px' }}>
          <span>Staged/Unstaged Changes</span>
          <button className="btn-text" onClick={handleStageAll}>Stage All</button>
        </div>
        <div className="git-changes-list" style={{ flex: 1, overflow: 'auto' }}>
          {files.length === 0 ? (
            <div className="sessions-placeholder">No changes detected.</div>
          ) : (
            files.map(f => {
              let statusLabel = f.status;
              let statusClass = 'git-status-untracked';
              if (f.status === 'M') statusClass = 'git-status-M';
              else if (f.status === 'A') statusClass = 'git-status-A';
              else if (f.status === 'D') statusClass = 'git-status-D';
              else if (f.status === '??') {
                statusLabel = 'U';
                statusClass = 'git-status-untracked';
              }
              return (
                <div key={f.path} className="git-change-item" onClick={() => openGitDiff(f.path)}>
                  <div className="git-file-info">
                    <span className={`git-status-indicator ${statusClass}`}>{statusLabel}</span>
                    <span className="git-file-path" title={f.path}>{f.path}</span>
                  </div>
                  <div className="git-item-actions">
                    <button className="btn-text stage-btn" title="Stage Change" onClick={(e) => { e.stopPropagation(); handleStageFile(f.path); }}>+</button>
                  </div>
                </div>
              );
            })
          )}
        </div>
        <div className="git-commit-box">
          <textarea
            value={commitMsg}
            onChange={(e) => setCommitMsg(e.target.value)}
            placeholder="Commit message... (Cmd+Enter to commit)"
            onKeyDown={(e) => {
              if ((e.metaKey || e.ctrlKey) && e.key === 'Enter') {
                e.preventDefault();
                handleCommit();
              }
            }}
          />
          <div className="git-commit-actions">
            <button className="btn btn-primary btn-block" onClick={handleCommit}>Commit</button>
            <button className="btn btn-secondary btn-block" onClick={handlePush} disabled={pushing}>{pushing ? 'Pushing...' : 'Push'}</button>
          </div>
        </div>
      </div>
    </div>
  );
}

// --- Component: Diagnostics Tab ---
function DiagnosticsTab() {
  return (
    <div className="diagnostics-wrapper" style={{ width: '100%', height: '100%', display: 'flex', flexDirection: 'column', padding: '12px' }}>
      <div className="diagnostics-header" style={{ fontWeight: 600, marginBottom: '8px' }}>Workspace Diagnostics</div>
      <div className="diagnostics-list" style={{ flex: 1, overflow: 'auto' }}>
        <div className="diagnostics-item-placeholder">
          <span className="diag-icon">✓</span>
          <span className="diag-text">No diagnostics found in workspace. Code is looking good!</span>
        </div>
      </div>
    </div>
  );
}

// --- Component: Tab Content Router ---
function TabContentRenderer({ tab, nodeId, onOpenFile }) {
  const { type } = tab;

  switch (type) {
    case 'terminal':
      return <TerminalTab ptyId={tab.data.ptyId} />;
    case 'editor':
      return <EditorTab tab={tab} nodeId={nodeId} />;
    case 'diff':
      return <DiffTab tab={tab} />;
    case 'browser':
      return <BrowserTab tab={tab} />;
    case 'explorer':
      return <ExplorerTab onOpenFile={onOpenFile} />;
    case 'git':
      return <GitTab />;
    case 'diagnostics':
      return <DiagnosticsTab />;
    case 'chat':
      return <ChatTab tab={tab} />;
    default:
      return <div className="sessions-placeholder">Unknown tab type: {type}</div>;
  }
}

// --- Component: Workspace Panel Leaf ---
function WorkspaceLeaf({ node, activePanelId, setActivePanelId, onSplit, onClosePanel, onTabChange, onAddTab, onCloseTab, onOpenFile }) {
  const { attention, chats } = useContext(WorkspaceContext);
  const isActive = activePanelId === node.id;
  const activeTab = node.tabs[node.activeTabIndex];
  const [showDropdown, setShowDropdown] = useState(false);
  const dropdownRef = useRef(null);

  useEffect(() => {
    function handleClickOutside(event) {
      if (dropdownRef.current && !dropdownRef.current.contains(event.target)) {
        setShowDropdown(false);
      }
    }
    document.addEventListener("mousedown", handleClickOutside);
    return () => document.removeEventListener("mousedown", handleClickOutside);
  }, []);

  const handlePanelClick = () => {
    if (!isActive) {
      setActivePanelId(node.id);
    }
  };

  const handleAddTab = (type) => {
    setShowDropdown(false);
    onAddTab(node.id, type);
  };

  return (
    <div
      className={`workspace-panel ${isActive ? 'active' : ''}`}
      onClick={handlePanelClick}
      style={{ display: 'flex', flexDirection: 'column', width: '100%', height: '100%', overflow: 'hidden' }}
    >
      {/* Panel Tabs Header */}
      <div className="panel-header" style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center' }}>
        <div className="panel-tabs" style={{ display: 'flex', flex: 1, overflowX: 'auto', overflowY: 'hidden' }}>
          {node.tabs.map((tab, idx) => {
            const isTabActive = node.activeTabIndex === idx;
            const isModified = tab.type === 'editor' && tab.data.content !== tab.data.originalContent;
            return (
              <div
                key={tab.id}
                className={`panel-tab-btn ${isTabActive ? 'active' : ''} ${isModified ? 'modified' : ''}`}
                onClick={(e) => {
                  e.stopPropagation();
                  setActivePanelId(node.id);
                  onTabChange(node.id, idx);
                }}
              >
                {attention[tabTarget(tab)] && (
                  <span className={`attention-dot attention-${attention[tabTarget(tab)]}`} title={ATTENTION_LABEL[attention[tabTarget(tab)]]} />
                )}
                {tab.type === 'chat' ? (
                  <span className={`tab-agent-icon agent-${tab.data.agent || 'other'}`}>
                    {chats.some((c) => c.chat_id === tab.data.chatId && c.view === 'terminal') ? <Icon name="terminal" size={13} /> : (AGENT_ICON[tab.data.agent] || <Icon name="sparkle" size={13} />)}
                  </span>
                ) : (
                  <Icon name={TAB_ICON[tab.type] || 'file'} size={13} className="tab-type-icon" />
                )}
                <span className="tab-title">{tab.title}</span>
                <span
                  className="tab-close"
                  role="button"
                  aria-label={`Close ${tab.title}`}
                  onClick={(e) => {
                    e.stopPropagation();
                    onCloseTab(node.id, idx);
                  }}
                >
                  <Icon name="x" size={12} strokeWidth={2.2} />
                </span>
              </div>
            );
          })}
          {/* Add Tab Button */}
          <div ref={dropdownRef} className="add-tab-btn-container" style={{ position: 'relative', alignSelf: 'center' }}>
            <button className="add-tab-btn" title="New tab" aria-label="New tab" onClick={(e) => { e.stopPropagation(); setShowDropdown(!showDropdown); }}><Icon name="plus" size={14} /></button>
            {showDropdown && (
              <div className="add-tab-dropdown show" style={{ position: 'fixed', zIndex: 1000 }} ref={(el) => {
                // Fixed so the panel's overflow doesn't clip it; placed under the + button.
                if (!el || !dropdownRef.current) return;
                const r = dropdownRef.current.getBoundingClientRect();
                el.style.top = `${r.bottom + 6}px`;
                el.style.left = `${Math.min(r.left, window.innerWidth - el.offsetWidth - 8)}px`;
              }}>
                {NEW_TAB_TYPES.map(([type, label]) => (
                  <div key={type} className="dropdown-item" onClick={() => handleAddTab(type)}>
                    <Icon name={TAB_ICON[type]} size={14} /> {label}
                  </div>
                ))}
              </div>
            )}
          </div>
        </div>

        {/* Panel Toolbar */}
        <div className="panel-toolbar">
          <button className="toolbar-btn" title="Split right" aria-label="Split right" onClick={(e) => { e.stopPropagation(); onSplit(node.id, 'hsplit'); }}><Icon name="splitH" size={14} /></button>
          <button className="toolbar-btn" title="Split down" aria-label="Split down" onClick={(e) => { e.stopPropagation(); onSplit(node.id, 'vsplit'); }}><Icon name="splitV" size={14} /></button>
          <button className="toolbar-btn close-btn" title="Close panel" aria-label="Close panel" onClick={(e) => { e.stopPropagation(); onClosePanel(node.id); }}><Icon name="x" size={14} /></button>
        </div>
      </div>

      {/* Tab Content Container */}
      <div className="panel-content" style={{ flex: 1, overflow: 'hidden', position: 'relative' }}>
        {activeTab ? (
          <TabContentRenderer
            tab={activeTab}
            nodeId={node.id}
            onOpenFile={onOpenFile}
          />
        ) : (
          <div className="sessions-placeholder">No tabs open. Use + to add one.</div>
        )}
      </div>
    </div>
  );
}

// --- Component: Workspace Panel Split ---
function WorkspaceSplit({ node, activePanelId, setActivePanelId, onSplit, onClosePanel, onTabChange, onAddTab, onCloseTab, onOpenFile }) {
  const containerRef = useRef(null);
  const [ratio, setRatio] = useState(node.ratio);
  const { saveLayout } = useContext(WorkspaceContext);

  useEffect(() => {
    setRatio(node.ratio);
  }, [node.ratio]);

  const handleMouseDown = (e) => {
    e.preventDefault();
    const startX = e.clientX;
    const startY = e.clientY;
    const startRatio = node.ratio;
    const rect = containerRef.current.getBoundingClientRect();

    const handleMouseMove = (ev) => {
      let newRatio;
      if (node.type === 'hsplit') {
        const deltaX = ev.clientX - startX;
        newRatio = Math.max(0.1, Math.min(0.9, startRatio + (deltaX / rect.width)));
      } else {
        const deltaY = ev.clientY - startY;
        newRatio = Math.max(0.1, Math.min(0.9, startRatio + (deltaY / rect.height)));
      }
      node.ratio = newRatio;
      setRatio(newRatio);
    };

    const handleMouseUp = () => {
      window.removeEventListener('mousemove', handleMouseMove);
      window.removeEventListener('mouseup', handleMouseUp);
      saveLayout();
    };

    window.addEventListener('mousemove', handleMouseMove);
    window.addEventListener('mouseup', handleMouseUp);
  };

  const containerClass = node.type === 'hsplit' ? 'split-container hsplit' : 'split-container vsplit';
  const flexDirection = node.type === 'hsplit' ? 'row' : 'column';

  return (
    <div ref={containerRef} className={containerClass} style={{ display: 'flex', flexDirection, width: '100%', height: '100%', overflow: 'hidden' }}>
      <div className="split-panel" style={{ flex: ratio, overflow: 'hidden', position: 'relative' }}>
        <WorkspaceNode
          node={node.left}
          activePanelId={activePanelId}
          setActivePanelId={setActivePanelId}
          onSplit={onSplit}
          onClosePanel={onClosePanel}
          onTabChange={onTabChange}
          onAddTab={onAddTab}
          onCloseTab={onCloseTab}
          onOpenFile={onOpenFile}
        />
      </div>
      <div className={`splitter ${node.type}`} onMouseDown={handleMouseDown} />
      <div className="split-panel" style={{ flex: 1 - ratio, overflow: 'hidden', position: 'relative' }}>
        <WorkspaceNode
          node={node.right}
          activePanelId={activePanelId}
          setActivePanelId={setActivePanelId}
          onSplit={onSplit}
          onClosePanel={onClosePanel}
          onTabChange={onTabChange}
          onAddTab={onAddTab}
          onCloseTab={onCloseTab}
          onOpenFile={onOpenFile}
        />
      </div>
    </div>
  );
}

// --- Component: Workspace Node (Split/Leaf Router) ---
function WorkspaceNode({ node, activePanelId, setActivePanelId, onSplit, onClosePanel, onTabChange, onAddTab, onCloseTab, onOpenFile }) {
  if (!node) return null;

  if (node.type === 'leaf') {
    return (
      <WorkspaceLeaf
        node={node}
        activePanelId={activePanelId}
        setActivePanelId={setActivePanelId}
        onSplit={onSplit}
        onClosePanel={onClosePanel}
        onTabChange={onTabChange}
        onAddTab={onAddTab}
        onCloseTab={onCloseTab}
        onOpenFile={onOpenFile}
      />
    );
  }

  return (
    <WorkspaceSplit
      node={node}
      activePanelId={activePanelId}
      setActivePanelId={setActivePanelId}
      onSplit={onSplit}
      onClosePanel={onClosePanel}
      onTabChange={onTabChange}
      onAddTab={onAddTab}
      onCloseTab={onCloseTab}
      onOpenFile={onOpenFile}
    />
  );
}

const NEW_TAB_TYPES = [
  ['terminal', 'Terminal'],
  ['chat', 'Agent chat'],
  ['explorer', 'Explorer'],
  ['git', 'Git status'],
  ['browser', 'Web browser'],
  ['diagnostics', 'Diagnostics'],
];

const ATTENTION_LABEL = { finished: 'Finished', needs_input: 'Needs input' };
const CHAT_STATUS_LABEL = { starting: 'Starting', idle: 'Ready', running: 'Working', waiting: 'Needs answer', exited: 'Stopped', terminal: 'In terminal', switching: 'Switching' };

// The server session a tab shows (a terminal or an agent chat), keyed the way
// notifications and attention are.
function tabTarget(tab) {
  if (!tab || !tab.data) return null;
  if (tab.type === 'terminal') return tab.data.ptyId || null;
  if (tab.type === 'chat') return tab.data.chatId || null;
  return null;
}

// --- Component: agent notification toasts ---
function Toasts({ toasts, onOpen, onDismiss }) {
  if (toasts.length === 0) return null;
  return (
    <div className="toast-stack" role="status" aria-live="polite">
      {toasts.map((t) => (
        <div key={t.id} className={`toast toast-${t.kind}`}>
          <button type="button" className="toast-body" onClick={() => onOpen(t)}>
            <span className="toast-title">{t.title}</span>
            <span className="toast-text">{t.body}</span>
          </button>
          <button type="button" className="toast-close" aria-label="Dismiss" onClick={() => onDismiss(t.id)}>✕</button>
        </div>
      ))}
    </div>
  );
}

// --- Main Application Shell ---
function App({ onOpenSettings }) {
  // Connection and Settings
  const [serverUrl, setServerUrl] = useState(() => {
    const saved = localStorage.getItem('ghost_mux_server_url');
    if (saved) return saved;
    if (window.location.protocol.startsWith('http')) return window.location.origin;
    return 'http://127.0.0.1:3030';
  });
  const [isConnected, setIsConnected] = useState(false);
  const [sessions, setSessions] = useState([]);
  const [chats, setChats] = useState([]);
  const [ptyStatus, setPtyStatus] = useState({});
  // Terminals whose agent finished or needs input since the user last looked.
  const [attention, setAttention] = useState({});
  const [toasts, setToasts] = useState([]);
  const handleNoteRef = useRef(() => {});
  // Terminals and chats currently on screen (see visiblePtyIds).
  const visibleRef = useRef([]);
  const openPtyRef = useRef(() => {});

  // Workspaces State
  const [workspaces, setWorkspaces] = useState([]);
  const [activeWorkspacePath, setActiveWorkspacePath] = useState('');

  // Layout State
  const [rootNode, setRootNode] = useState(null);
  const [activePanelId, setActivePanelId] = useState(null);
  const [activeMobileNodeId, setActiveMobileNodeId] = useState(null);

  // Layout Rerender Trigger
  const [layoutTrigger, setLayoutTrigger] = useState(0);

  // Sidebars
  const [activeSidebarTab, setActiveSidebarTab] = useState('explorer');
  const [sidebarCollapsed, setSidebarCollapsed] = useState(false);
  const [sidebarMobileOpen, setSidebarMobileOpen] = useState(false);

  // Mobile layout state
  const [width, setWidth] = useState(window.innerWidth);
  const [mobileAddMenuOpen, setMobileAddMenuOpen] = useState(false);

  useEffect(() => {
    const handleResize = () => setWidth(window.innerWidth);
    window.addEventListener('resize', handleResize);
    return () => window.removeEventListener('resize', handleResize);
  }, []);

  // Track visualViewport height so soft keyboard doesn't obscure terminal / extra-keys bar
  useEffect(() => {
    const updateViewportHeight = () => {
      const vv = window.visualViewport;
      const h = vv ? vv.height : window.innerHeight;
      document.documentElement.style.setProperty('--app-height', `${h}px`);
    };
    updateViewportHeight();
    if (window.visualViewport) {
      window.visualViewport.addEventListener('resize', updateViewportHeight);
      window.visualViewport.addEventListener('scroll', updateViewportHeight);
    }
    window.addEventListener('resize', updateViewportHeight);
    return () => {
      if (window.visualViewport) {
        window.visualViewport.removeEventListener('resize', updateViewportHeight);
        window.visualViewport.removeEventListener('scroll', updateViewportHeight);
      }
      window.removeEventListener('resize', updateViewportHeight);
    };
  }, []);

  const isMobile = width <= 768;

  // Save/Load layout functions
  const persistLayout = (node) => {
    const path = activeWorkspacePath || 'default';
    const key = 'ghost_mux_layout_' + path;
    if (node) {
      localStorage.setItem(key, JSON.stringify(serializeNode(node)));
    } else {
      localStorage.removeItem(key);
    }
    setLayoutTrigger(prev => prev + 1);
  };

  const saveLayout = () => {
    if (rootNode) {
      persistLayout(rootNode);
    }
  };

  useEffect(() => {
    if (!activeWorkspacePath) {
      setRootNode(null);
      return;
    }
    let saved = localStorage.getItem('ghost_mux_layout_' + activeWorkspacePath);
    if (!saved) {
      const globalSaved = localStorage.getItem('ghost_mux_layout');
      if (globalSaved) {
        saved = globalSaved;
        localStorage.setItem('ghost_mux_layout_' + activeWorkspacePath, globalSaved);
        localStorage.removeItem('ghost_mux_layout');
      }
    }
    if (saved) {
      try {
        const rootObj = JSON.parse(saved);
        const node = deserializeNode(rootObj);
        setRootNode(node);
        const leaves = getAllLeaves(node);
        if (leaves.length > 0) {
          setActivePanelId(leaves[0].id);
          setActiveMobileNodeId(leaves[0].id);
        }
      } catch (e) {
        console.error("Failed to load layout from storage for workspace: " + activeWorkspacePath, e);
        setRootNode(null);
      }
    } else {
      setRootNode(null);
    }
  }, [activeWorkspacePath]);

  // JSON-RPC implementation
  const callRpc = async (method, params = {}) => {
    try {
      const response = await fetch(`${serverUrl}/api`, {
        method: 'POST',
        headers: {
          'Content-Type': 'application/json'
        },
        body: JSON.stringify({ method, params })
      });
      if (response.status === 401) {
        reportUnauthorized();
        throw new Error('Not logged in');
      }
      // Failed methods answer 500 with the reason in the body.
      const data = await response.json().catch(() => null);
      if (!data) {
        throw new Error(`HTTP Error ${response.status}`);
      }
      if (data.status === 'success') {
        return data.result;
      } else {
        throw new Error(data.error || 'Server error');
      }
    } catch (err) {
      throw new Error(err.message || 'Network error');
    }
  };

  // Connection & Session Checker
  const checkConnection = async () => {
    try {
      const result = await callRpc('pty.list');
      setIsConnected(true);
      setSessions(result.sessions || []);
      callRpc('chat.list').then((r) => setChats(r.chats || [])).catch(() => {});

      try {
        const wsResult = await callRpc('workspaces.list');
        setWorkspaces(wsResult.workspaces || []);
        setActiveWorkspacePath(prev => prev || wsResult.active_path);
      } catch (err) {
        console.error("Failed to fetch workspaces list", err);
      }
    } catch (err) {
      setIsConnected(false);
      setSessions([]);
    }
  };

  const handleWorkspaceChange = async (path) => {
    try {
      await callRpc('workspaces.set_active', { path });
      setActiveWorkspacePath(path);
    } catch (err) {
      alert("Failed to switch workspace: " + err.message);
    }
  };

  const [folderPickerOpen, setFolderPickerOpen] = useState(false);
  const handleAddWorkspace = () => setFolderPickerOpen(true);

  // Errors are shown inside the picker, which stays open.
  const addWorkspace = async (path) => {
    const res = await callRpc('workspaces.add', { path });
    setWorkspaces(prev => {
      if (!prev.some(w => w.path === res.workspace.path)) {
        return [...prev, res.workspace];
      }
      return prev;
    });
    setActiveWorkspacePath(res.workspace.path);
    setFolderPickerOpen(false);
  };

  const handleRemoveWorkspace = async (pathToRemove) => {
    if (workspaces.length <= 1) {
      alert("Cannot remove the only workspace.");
      return;
    }
    if (!confirm("Are you sure you want to remove this workspace from the list?")) return;
    try {
      await callRpc('workspaces.remove', { path: pathToRemove });
      const wsResult = await callRpc('workspaces.list');
      setWorkspaces(wsResult.workspaces || []);
      setActiveWorkspacePath(wsResult.active_path);
    } catch (err) {
      alert("Failed to remove workspace: " + err.message);
    }
  };

  // Live session list: the server pushes it over /events whenever a session starts,
  // ends or changes, so every tab sees every session. Polling is only the fallback
  // while that socket is down.
  useEffect(() => {
    let socket = null;
    let stopped = false;
    let retryTimer = null;
    let staleTimer = null;
    let pollTimer = null;
    let lastMessageAt = 0;
    let delay = 500;

    const startPolling = () => {
      if (!pollTimer) pollTimer = setInterval(checkConnection, 3000);
    };
    const stopPolling = () => {
      clearInterval(pollTimer);
      pollTimer = null;
    };
    const drop = () => {
      if (!socket) return;
      socket.onopen = socket.onmessage = socket.onclose = socket.onerror = null;
      try {
        socket.close();
      } catch {
        // already closed
      }
      socket = null;
    };
    const scheduleRetry = () => {
      clearTimeout(retryTimer);
      retryTimer = setTimeout(openSocket, delay);
      delay = Math.min(delay * 2, 5000);
    };
    const armStale = () => {
      clearTimeout(staleTimer);
      // The server sends a heartbeat every 15s.
      staleTimer = setTimeout(() => {
        drop();
        startPolling();
        scheduleRetry();
      }, 40000);
    };
    function openSocket() {
      if (stopped) return;
      drop();
      const s = new WebSocket(`${wsBaseUrl(serverUrl)}/events`);
      socket = s;
      lastMessageAt = Date.now();
      s.onopen = () => {
        delay = 500;
        armStale();
        stopPolling();
        checkConnection();
      };
      s.onmessage = (event) => {
        lastMessageAt = Date.now();
        armStale();
        let msg;
        try {
          msg = JSON.parse(event.data);
        } catch {
          return;
        }
        if (msg.type === 'sessions') {
          setSessions(msg.sessions || []);
          if (msg.chats) setChats(msg.chats);
          setIsConnected(true);
        } else if (msg.type === 'notify') {
          handleNoteRef.current(msg);
        } else if (msg.type === 'error' && msg.code === 'unauthorized') {
          reportUnauthorized();
        }
      };
      s.onclose = (event) => {
        if (socket !== s) return;
        if (event.code === 4401) delay = 5000;
        socket = null;
        clearTimeout(staleTimer);
        setIsConnected(false);
        startPolling();
        scheduleRetry();
      };
    }
    const onResume = () => {
      if (stopped || document.visibilityState !== 'visible') return;
      if (!socket || socket.readyState !== WebSocket.OPEN || Date.now() - lastMessageAt > 20000) {
        delay = 500;
        openSocket();
      }
    };

    document.addEventListener('visibilitychange', onResume);
    window.addEventListener('online', onResume);
    window.addEventListener('focus', onResume);
    checkConnection();
    openSocket();
    return () => {
      stopped = true;
      clearTimeout(retryTimer);
      clearTimeout(staleTimer);
      stopPolling();
      drop();
      document.removeEventListener('visibilitychange', onResume);
      window.removeEventListener('online', onResume);
      window.removeEventListener('focus', onResume);
    };
  }, [serverUrl]);

  // Handle server url changes
  const handleServerUrlChange = (e) => {
    const val = e.target.value.trim();
    setServerUrl(val);
    localStorage.setItem('ghost_mux_server_url', val);
  };

  // Spawn Root Terminal (Fallback/First run)
  const spawnRootTerminal = async () => {
    try {
      const res = await callRpc('pty.spawn', { cwd: activeWorkspacePath || '.' });
      checkConnection();

      const newRoot = new LayoutNode('leaf', nextNodeId++);
      newRoot.tabs.push({
        id: nextNodeId++,
        type: 'terminal',
        title: `Terminal (${shortPtyId(res.pty_id)})`,
        data: { ptyId: res.pty_id }
      });
      newRoot.activeTabIndex = 0;

      setRootNode(newRoot);
      setActivePanelId(newRoot.id);
      setActiveMobileNodeId(newRoot.id);
      persistLayout(newRoot);
    } catch (err) {
      alert("Failed to spawn session: " + err.message);
    }
  };

  // Attach an existing PTY session to active workspace panel
  const attachPtyToWorkspace = (ptyId) => {
    let newRoot = rootNode;
    if (!newRoot) {
      newRoot = new LayoutNode('leaf', nextNodeId++);
      newRoot.tabs.push({
        id: nextNodeId++,
        type: 'terminal',
        title: `Terminal (${shortPtyId(ptyId)})`,
        data: { ptyId }
      });
      newRoot.activeTabIndex = 0;
      setRootNode(newRoot);
      setActivePanelId(newRoot.id);
      setActiveMobileNodeId(newRoot.id);
      persistLayout(newRoot);
      return;
    }

    let targetNode = findNodeById(newRoot, activePanelId);
    if (!targetNode) {
      const leaves = getAllLeaves(newRoot);
      targetNode = leaves.find(l => l.tabs.length === 0) || leaves[0];
      setActivePanelId(targetNode.id);
    }

    if (targetNode) {
      const existingIdx = targetNode.tabs.findIndex(t => t.type === 'terminal' && t.data.ptyId === ptyId);
      if (existingIdx !== -1) {
        targetNode.activeTabIndex = existingIdx;
      } else {
        targetNode.tabs.push({
          id: nextNodeId++,
          type: 'terminal',
          title: `Terminal (${shortPtyId(ptyId)})`,
          data: { ptyId }
        });
        targetNode.activeTabIndex = targetNode.tabs.length - 1;
      }
      setActiveMobileNodeId(targetNode.id);
      setRootNode({ ...newRoot });
      persistLayout(newRoot);
    }
  };

  // Closing a tab only closes this view: the session keeps running on the server
  // for every other tab and device, and stays in the Sessions list. A session whose
  // program already exited is cleaned up along with its last view.
  const detachTerminal = (ptyId) => {
    const views = rootNode
      ? getAllLeaves(rootNode).flatMap(leaf => leaf.tabs).filter(t => t.type === 'terminal' && t.data.ptyId === ptyId).length
      : 0;
    if (views > 1) return;
    const session = activeTerminals[ptyId];
    if (session && session.endedReason === 'exited') {
      callRpc('pty.close', { pty_id: ptyId }).catch(() => {});
    }
    if (session) {
      session.close();
      delete activeTerminals[ptyId];
    }
  };

  // End a session for everyone: stops its programs and closes every view of it.
  const closePtyFromServer = async (ptyId) => {
    try {
      await callRpc('pty.close', { pty_id: ptyId });
      if (activeTerminals[ptyId]) {
        activeTerminals[ptyId].close();
        delete activeTerminals[ptyId];
      }
      if (rootNode) {
        const cleanPtyFromNode = (n) => {
          if (!n) return;
          if (n.type === 'leaf') {
            const idx = n.tabs.findIndex(t => t.type === 'terminal' && t.data.ptyId === ptyId);
            if (idx !== -1) {
              closeTabInNode(n.id, idx);
            }
          } else {
            cleanPtyFromNode(n.left);
            cleanPtyFromNode(n.right);
          }
        };
        cleanPtyFromNode(rootNode);
      }
      checkConnection();
    } catch (err) {
      alert("Failed to close PTY: " + err.message);
    }
  };

  // --- Agent chats ---
  // Like terminals, a chat keeps running on the server when its tab closes; one
  // whose agent already stopped is cleaned up along with its last view.
  const chatViews = (chatId) => (rootNode
    ? getAllLeaves(rootNode).flatMap((leaf) => leaf.tabs).filter((t) => t.type === 'chat' && t.data.chatId === chatId).length
    : 0);

  const detachChat = (chatId) => {
    if (chatViews(chatId) > 1) return;
    dropChatStore(chatId);
    const chat = chats.find((c) => c.chat_id === chatId);
    if (chat && chat.pty_id && activeTerminals[chat.pty_id]) {
      activeTerminals[chat.pty_id].close();
      delete activeTerminals[chat.pty_id];
    }
    if (chat && chat.exited) callRpc('chat.close', { chat_id: chatId }).catch(() => {});
  };

  const chatTab = (chat) => ({
    id: nextNodeId++,
    type: 'chat',
    title: chat ? (chat.title || chat.agent_label) : 'Agent Chat',
    data: { chatId: chat ? chat.chat_id : null, agent: chat ? chat.agent : null },
  });

  const attachChatToWorkspace = (chatId) => {
    const chat = chats.find((c) => c.chat_id === chatId) || { chat_id: chatId };
    let newRoot = rootNode;
    if (!newRoot) {
      newRoot = new LayoutNode('leaf', nextNodeId++);
      newRoot.tabs.push(chatTab(chat));
      setRootNode(newRoot);
      setActivePanelId(newRoot.id);
      setActiveMobileNodeId(newRoot.id);
      persistLayout(newRoot);
      return;
    }
    for (const leaf of getAllLeaves(newRoot)) {
      const idx = leaf.tabs.findIndex((t) => t.type === 'chat' && t.data.chatId === chatId);
      if (idx !== -1) {
        leaf.activeTabIndex = idx;
        setActivePanelId(leaf.id);
        setActiveMobileNodeId(leaf.id);
        setRootNode({ ...newRoot });
        persistLayout(newRoot);
        return;
      }
    }
    let target = findNodeById(newRoot, activePanelId) || getAllLeaves(newRoot)[0];
    target.tabs.push(chatTab(chat));
    target.activeTabIndex = target.tabs.length - 1;
    setActivePanelId(target.id);
    setActiveMobileNodeId(target.id);
    setRootNode({ ...newRoot });
    persistLayout(newRoot);
  };

  // Opens a fresh chat tab (it shows the agent picker).
  const newChatTab = () => {
    if (!rootNode) {
      const root = new LayoutNode('leaf', nextNodeId++);
      root.tabs.push(chatTab(null));
      setRootNode(root);
      setActivePanelId(root.id);
      setActiveMobileNodeId(root.id);
      persistLayout(root);
      return;
    }
    const target = findNodeById(rootNode, isMobile ? activeMobileNodeId : activePanelId) || getAllLeaves(rootNode)[0];
    handleAddTab(target.id, 'chat');
    setActiveMobileNodeId(target.id);
  };

  const endChat = async (chat) => {
    if (!chat.exited && !confirm(`End this ${chat.agent_label} chat? The agent stops for every tab and device.`)) return;
    try {
      await callRpc('chat.close', { chat_id: chat.chat_id });
    } catch {
      // already gone
    }
    dropChatStore(chat.chat_id);
    if (rootNode) {
      getAllLeaves(rootNode).forEach((leaf) => {
        leaf.tabs = leaf.tabs.filter((t) => !(t.type === 'chat' && t.data.chatId === chat.chat_id));
        if (leaf.activeTabIndex >= leaf.tabs.length) leaf.activeTabIndex = Math.max(0, leaf.tabs.length - 1);
      });
      setRootNode({ ...rootNode });
      persistLayout(rootNode);
    }
    checkConnection();
  };

  // A chat tab picked its agent, or went back to the picker.
  const updateTab = (tab, patch) => {
    if (patch.title) tab.title = patch.title;
    Object.assign(tab.data, patch.data || {});
    if (rootNode) {
      setRootNode({ ...rootNode });
      persistLayout(rootNode);
    }
  };

  // --- Agent notifications ---
  const dismissToast = (id) => setToasts((prev) => prev.filter((t) => t.id !== id));

  handleNoteRef.current = async (raw) => {
    const note = { ...raw, target: raw.pty_id || raw.chat_id };
    const onScreen = document.visibilityState === 'visible';
    // Already in front of the user: nothing to announce.
    if (onScreen && visibleRef.current.includes(note.target)) return;
    setAttention((prev) => ({ ...prev, [note.target]: note.kind }));
    if (onScreen) {
      setToasts((prev) => [...prev.filter((t) => t.target !== note.target), note].slice(-4));
      setTimeout(() => dismissToast(note.id), 10000);
      if (navigator.vibrate) navigator.vibrate(note.kind === 'needs_input' ? [80, 60, 80] : 60);
    } else if (!(await hasPushSubscription())) {
      // No push on this device: the page itself (still running in the
      // background, as desktop browsers allow) raises the notification.
      showLocalNotification(note);
    }
  };

  openPtyRef.current = (ptyId) => {
    if (!ptyId) return;
    attachPtyToWorkspace(ptyId);
    setSidebarMobileOpen(false);
  };
  const openChatRef = useRef(() => {});
  openChatRef.current = (chatId) => {
    if (!chatId) return;
    attachChatToWorkspace(chatId);
    setSidebarMobileOpen(false);
  };

  // A notification was clicked (the service worker forwards it), or the app was
  // opened from one with `?pty=<id>`.
  useEffect(() => {
    const onMessage = (event) => {
      if (event.data?.type === 'open-pty') openPtyRef.current(event.data.ptyId);
      if (event.data?.type === 'open-chat') openChatRef.current(event.data.chatId);
    };
    navigator.serviceWorker?.addEventListener('message', onMessage);
    return () => navigator.serviceWorker?.removeEventListener('message', onMessage);
  }, []);
  const pendingPty = useRef(new URLSearchParams(location.search).get('pty'));
  useEffect(() => {
    const ptyId = pendingPty.current;
    if (!ptyId || !activeWorkspacePath || !sessions.some((s) => s.pty_id === ptyId)) return;
    pendingPty.current = null;
    history.replaceState(null, '', location.pathname);
    // Let the workspace's saved layout load first, then add the terminal to it.
    setTimeout(() => openPtyRef.current(ptyId), 50);
  }, [sessions, activeWorkspacePath]);
  const pendingChat = useRef(new URLSearchParams(location.search).get('chat'));
  useEffect(() => {
    const chatId = pendingChat.current;
    if (!chatId || !activeWorkspacePath || !chats.some((c) => c.chat_id === chatId)) return;
    pendingChat.current = null;
    history.replaceState(null, '', location.pathname);
    setTimeout(() => openChatRef.current(chatId), 50);
  }, [chats, activeWorkspacePath]);

  // Terminals the user is looking at no longer need attention.
  const visiblePtyIds = rootNode
    ? (isMobile
      ? (() => {
        const leaves = getAllLeaves(rootNode);
        const leaf = leaves.find((l) => l.id === activeMobileNodeId) || leaves[0];
        const tab = leaf && leaf.tabs[leaf.activeTabIndex];
        return tabTarget(tab) ? [tabTarget(tab)] : [];
      })()
      : getAllLeaves(rootNode).map((l) => tabTarget(l.tabs[l.activeTabIndex])).filter(Boolean))
    : [];
  visibleRef.current = visiblePtyIds;
  const visibleKey = visiblePtyIds.join(',');
  useEffect(() => {
    const clear = () => {
      if (document.visibilityState !== 'visible') return;
      setAttention((prev) => {
        const seen = visibleKey.split(',').filter((id) => id && prev[id]);
        if (seen.length === 0) return prev;
        const next = { ...prev };
        seen.forEach((id) => delete next[id]);
        return next;
      });
    };
    clear();
    document.addEventListener('visibilitychange', clear);
    return () => document.removeEventListener('visibilitychange', clear);
  }, [visibleKey, attention]);
  useEffect(() => {
    // Forget sessions that are gone, and keep the app icon badge in step.
    const live = new Set([...sessions.map((s) => s.pty_id), ...chats.map((c) => c.chat_id)]);
    const ids = Object.keys(attention);
    if (isConnected && ids.some((id) => !live.has(id))) {
      setAttention((prev) => Object.fromEntries(Object.entries(prev).filter(([id]) => live.has(id))));
      return;
    }
    setAppBadge(ids.length);
  }, [attention, sessions, chats, isConnected]);

  // Real-time terminal state updater
  const onPtyEvent = (ptyId, runningAgent, lastEvent) => {
    setPtyStatus(prev => ({
      ...prev,
      [ptyId]: { runningAgent, lastEvent }
    }));
  };

  // Split panel mutation
  const handleSplitPanel = async (nodeId, splitType) => {
    const newRoot = rootNode;
    const node = findNodeById(newRoot, nodeId);
    if (!node) return;

    const oldTabs = [...node.tabs];
    const oldActiveIndex = node.activeTabIndex;
    const leftId = nextNodeId++;
    const rightId = nextNodeId++;

    node.type = splitType;
    node.ratio = 0.5;

    node.left = new LayoutNode('leaf', leftId);
    node.left.tabs = oldTabs;
    node.left.activeTabIndex = oldActiveIndex;

    node.right = new LayoutNode('leaf', rightId);
    node.right.tabs = [{
      id: nextNodeId++,
      type: 'terminal',
      title: 'Terminal (Spawning...)',
      data: { ptyId: null }
    }];
    node.right.activeTabIndex = 0;

    setActivePanelId(rightId);
    setRootNode({ ...newRoot });
    persistLayout(newRoot);

    try {
      const res = await callRpc('pty.spawn', { cwd: activeWorkspacePath || '.' });
      node.right.tabs[0].title = `Terminal (${shortPtyId(res.pty_id)})`;
      node.right.tabs[0].data.ptyId = res.pty_id;
      setRootNode({ ...newRoot });
      persistLayout(newRoot);
    } catch (err) {
      console.error("Failed to spawn split terminal PTY", err);
    }
  };

  // Close panel leaf mutation
  const handleClosePanel = (nodeId) => {
    if (!rootNode) return;
    const newRoot = rootNode;

    const node = findNodeById(newRoot, nodeId);
    if (!node) return;

    if (node.type === 'leaf') {
      node.tabs.forEach(tab => {
        if (tab.type === 'terminal' && tab.data.ptyId) {
          detachTerminal(tab.data.ptyId);
        }
        if (tab.type === 'chat' && tab.data.chatId) {
          detachChat(tab.data.chatId);
        }
      });
    }

    const parent = findParentNode(newRoot, nodeId);
    if (!parent) {
      setRootNode(null);
      setActivePanelId(null);
      persistLayout(null);
      return;
    }

    const sibling = (parent.left.id === nodeId) ? parent.right : parent.left;
    const grandparent = findParentNode(newRoot, parent.id);

    if (!grandparent) {
      setRootNode(sibling);
      const leaves = getAllLeaves(sibling);
      if (leaves.length > 0) {
        setActivePanelId(leaves[0].id);
        setActiveMobileNodeId(leaves[0].id);
      }
    } else {
      if (grandparent.left.id === parent.id) {
        grandparent.left = sibling;
      } else {
        grandparent.right = sibling;
      }
      setRootNode({ ...newRoot });
      const leaves = getAllLeaves(newRoot);
      if (leaves.length > 0) {
        setActivePanelId(leaves[0].id);
        setActiveMobileNodeId(leaves[0].id);
      }
    }
    persistLayout(newRoot);
  };

  // Tab switching
  const handleTabChange = (nodeId, index) => {
    const newRoot = rootNode;
    const node = findNodeById(newRoot, nodeId);
    if (node) {
      node.activeTabIndex = index;
      setRootNode({ ...newRoot });
      persistLayout(newRoot);
    }
  };

  // Add new Tab template
  const handleAddTab = async (nodeId, type) => {
    const newRoot = rootNode;
    const node = findNodeById(newRoot, nodeId);
    if (!node) return;

    if (type === 'terminal') {
      const tempTabId = nextNodeId++;
      const newTab = {
        id: tempTabId,
        type: 'terminal',
        title: 'Terminal (Spawning...)',
        data: { ptyId: null }
      };
      node.tabs.push(newTab);
      node.activeTabIndex = node.tabs.length - 1;
      setRootNode({ ...newRoot });
      saveLayout();

      try {
        const res = await callRpc('pty.spawn', { cwd: activeWorkspacePath || '.' });
        newTab.title = `Terminal (${shortPtyId(res.pty_id)})`;
        newTab.data.ptyId = res.pty_id;
        setRootNode({ ...newRoot });
        persistLayout(newRoot);
      } catch (err) {
        console.error("Spawning PTY tab failed", err);
      }
    } else {
      let title = 'Explorer';
      if (type === 'git') title = 'Git Status';
      else if (type === 'browser') title = 'Browser';
      else if (type === 'diagnostics') title = 'Diagnostics';
      else if (type === 'chat') title = 'Agent Chat';

      node.tabs.push({
        id: nextNodeId++,
        type,
        title,
        data: type === 'browser' ? { url: 'https://google.com' } : {}
      });
      node.activeTabIndex = node.tabs.length - 1;
      setRootNode({ ...newRoot });
      persistLayout(newRoot);
    }
  };

  // Close specific tab
  const handleCloseTab = (nodeId, index) => {
    closeTabInNode(nodeId, index);
  };

  const closeTabInNode = (nodeId, index) => {
    const newRoot = rootNode;
    const node = findNodeById(newRoot, nodeId);
    if (!node) return;

    const tab = node.tabs[index];
    if (tab && tab.type === 'terminal' && tab.data.ptyId) {
      detachTerminal(tab.data.ptyId);
    }
    if (tab && tab.type === 'chat' && tab.data.chatId) {
      detachChat(tab.data.chatId);
    }

    node.tabs.splice(index, 1);

    if (node.tabs.length === 0) {
      handleClosePanel(nodeId);
    } else {
      if (node.activeTabIndex >= node.tabs.length) {
        node.activeTabIndex = node.tabs.length - 1;
      }
      setRootNode({ ...newRoot });
      persistLayout(newRoot);
    }
  };

  // Open file in editor tab helper
  const openFileInEditor = async (filePath) => {
    try {
      const res = await callRpc('fs.read_file', { path: filePath });
      const fileName = filePath.split('/').pop();

      let newRoot = rootNode;
      if (!newRoot) {
        newRoot = new LayoutNode('leaf', nextNodeId++);
        setRootNode(newRoot);
        setActivePanelId(newRoot.id);
        setActiveMobileNodeId(newRoot.id);
      }

      let targetNode = findNodeById(newRoot, activePanelId);
      if (!targetNode) {
        const leaves = getAllLeaves(newRoot);
        if (leaves.length > 0) {
          targetNode = leaves[0];
          setActivePanelId(targetNode.id);
        } else {
          newRoot = new LayoutNode('leaf', nextNodeId++);
          setRootNode(newRoot);
          targetNode = newRoot;
          setActivePanelId(newRoot.id);
          setActiveMobileNodeId(newRoot.id);
        }
      }

      const existingIdx = targetNode.tabs.findIndex(t => t.type === 'editor' && t.data.path === filePath);
      if (existingIdx !== -1) {
        targetNode.activeTabIndex = existingIdx;
      } else {
        targetNode.tabs.push({
          id: nextNodeId++,
          type: 'editor',
          title: fileName,
          data: {
            path: filePath,
            content: res.content || '',
            originalContent: res.content || ''
          }
        });
        targetNode.activeTabIndex = targetNode.tabs.length - 1;
      }

      setRootNode({ ...newRoot });
      persistLayout(newRoot);
    } catch (err) {
      alert("Failed to read file: " + err.message);
    }
  };

  // Open git diff in diff tab helper
  const openGitDiff = async (filePath) => {
    try {
      const res = await callRpc('git.diff', { cwd: activeWorkspacePath || '.', path: filePath });
      const fileName = filePath.split('/').pop();

      let newRoot = rootNode;
      if (!newRoot) {
        newRoot = new LayoutNode('leaf', nextNodeId++);
        setRootNode(newRoot);
        setActivePanelId(newRoot.id);
        setActiveMobileNodeId(newRoot.id);
      }

      let targetNode = findNodeById(newRoot, activePanelId);
      if (!targetNode) {
        const leaves = getAllLeaves(newRoot);
        if (leaves.length > 0) {
          targetNode = leaves[0];
          setActivePanelId(targetNode.id);
        } else {
          newRoot = new LayoutNode('leaf', nextNodeId++);
          setRootNode(newRoot);
          targetNode = newRoot;
          setActivePanelId(newRoot.id);
          setActiveMobileNodeId(newRoot.id);
        }
      }

      const existingIdx = targetNode.tabs.findIndex(t => t.type === 'diff' && t.data.path === filePath);
      if (existingIdx !== -1) {
        targetNode.activeTabIndex = existingIdx;
        targetNode.tabs[existingIdx].data.diff = res.diff || '';
      } else {
        targetNode.tabs.push({
          id: nextNodeId++,
          type: 'diff',
          title: `diff: ${fileName}`,
          data: {
            path: filePath,
            diff: res.diff || ''
          }
        });
        targetNode.activeTabIndex = targetNode.tabs.length - 1;
      }

      setRootNode({ ...newRoot });
      persistLayout(newRoot);
    } catch (err) {
      alert("Failed to load git diff: " + err.message);
    }
  };

  const activeWorkspace = workspaces.find(w => w.path === activeWorkspacePath);
  const activeWorkspaceName = activeWorkspace ? activeWorkspace.name : 'Workspace Root';

  // Workspace context state
  const contextValue = {
    serverUrl,
    isConnected,
    callRpc,
    openGitDiff,
    onPtyEvent,
    saveLayout,
    activePanelId,
    setActivePanelId,
    activeWorkspacePath,
    activeWorkspaceName,
    isMobile,
    attention,
    updateTab,
    sessions,
    chats,
    // A chat shows its agent's own UI with the regular terminal view.
    renderTerminal: (ptyId) => <TerminalTab ptyId={ptyId} />,
    releaseTerminal: (ptyId) => {
      const session = activeTerminals[ptyId];
      if (session) {
        session.close();
        delete activeTerminals[ptyId];
      }
    }
  };

  // Mobile Workspace render elements — flatten ALL tabs across ALL leaves so every tab is visible
  const leaves = rootNode ? getAllLeaves(rootNode) : [];
  const allMobileTabs = leaves.flatMap(leaf =>
    leaf.tabs.map((tab, tabIndex) => ({
      leafId: leaf.id,
      tabIndex,
      tab,
      isActive: leaf.id === activeMobileNodeId && leaf.activeTabIndex === tabIndex,
      key: `${leaf.id}-${tab.id}`
    }))
  );
  let activeMobileLeaf = leaves.find(l => l.id === activeMobileNodeId);
  if (leaves.length > 0 && !activeMobileLeaf) {
    activeMobileLeaf = leaves[0];
  }
  const activeMobileTab = activeMobileLeaf ? activeMobileLeaf.tabs[activeMobileLeaf.activeTabIndex] : null;
  const activeMobileTargetId = activeMobileLeaf ? activeMobileLeaf.id : activePanelId;

  const chatInTerminal = (tab) => chats.some((c) => c.chat_id === tab.data.chatId && c.view === 'terminal');
  // Terminals a chat handed its conversation to are shown inside that chat.
  const chatPtys = new Set(chats.map((c) => c.pty_id).filter(Boolean));

  // Every session on the server, this workspace's first (server order is oldest first).
  const sortedSessions = [...sessions].filter((s) => !chatPtys.has(s.pty_id)).sort(
    (a, b) => (a.cwd === activeWorkspacePath ? 0 : 1) - (b.cwd === activeWorkspacePath ? 0 : 1)
  );

  const endSession = (s) => {
    if (!s.exited && !confirm(`End terminal ${shortPtyId(s.pty_id)}? Its programs stop for every tab and device.`)) return;
    closePtyFromServer(s.pty_id);
  };

  const getTabIcon = (type) => <Icon name={TAB_ICON[type] || 'file'} size={14} />;

  return (
    <WorkspaceContext.Provider value={contextValue}>
      <div className={`app-container ${sidebarCollapsed ? 'sidebar-collapsed' : ''}`}>
        {/* Top brand header bar */}
        <header className="app-header">
          <div className="brand">
            <button
              className="sidebar-toggle-btn"
              title="Toggle sidebar"
              aria-label="Toggle sidebar"
              onClick={() => {
                if (isMobile) {
                  setSidebarMobileOpen(!sidebarMobileOpen);
                } else {
                  setSidebarCollapsed(!sidebarCollapsed);
                }
              }}
            >
              <Icon name={isMobile ? 'menu' : 'sidebar'} size={18} />
            </button>
            <span className="logo"><GhostLogo size={15} /></span>
            <span className="title">Ghost-mux</span>
          </div>

          <div className="header-controls">
            {/* Connection settings input */}
            <div className={`input-group ${isConnected ? 'is-online' : 'is-offline'}`} title={isConnected ? 'Connected' : 'Disconnected'}>
              <span className={`status-indicator ${isConnected ? 'on' : 'off'}`} aria-label={isConnected ? 'Connected' : 'Disconnected'} />
              <input type="text" value={serverUrl} onChange={handleServerUrlChange} placeholder="http://127.0.0.1:3030" aria-label="Server address" />
            </div>

            {onOpenSettings && (
              <button type="button" className="header-icon-btn" onClick={onOpenSettings} title="Security & notifications" aria-label="Security and notifications">
                <Icon name="bell" size={17} />
                {Object.keys(attention).length > 0 && <span className="header-icon-dot" />}
              </button>
            )}

            {/* Topbar Spawn Terminal fallback */}
            {isConnected && (
              <button className="btn btn-accent header-spawn-btn" onClick={spawnRootTerminal} title="New terminal">
                <Icon name="plus" size={15} strokeWidth={2.2} /> {isMobile ? 'Term' : 'New terminal'}
              </button>
            )}
          </div>
        </header>

        {/* Main layout container */}
        <main className="app-workspace">
          {/* Workspace Tabs Rail (Vertical Tabs) */}
          {isConnected && workspaces.length > 0 && (
            <div className={`workspace-tabs-rail ${sidebarMobileOpen ? 'open' : ''}`}>
              <div className="workspace-tabs-list">
                {workspaces.map(ws => {
                  const isActive = ws.path === activeWorkspacePath;
                  const initials = ws.name 
                    ? ws.name.split(/[-_\s]+/).map(w => w[0]).join('').substring(0, 3).toUpperCase() 
                    : '?';
                  return (
                    <div 
                      key={ws.path}
                      className={`workspace-tab-item ${isActive ? 'active' : ''}`}
                      onClick={() => handleWorkspaceChange(ws.path)}
                    >
                      <div className="workspace-tab-avatar" title={`${ws.name} (${ws.path})`}>
                        {initials}
                      </div>
                      <span className="workspace-tab-tooltip">{ws.name}</span>
                      
                      {workspaces.length > 1 && (
                        <button 
                          className="workspace-tab-close-btn"
                          onClick={(e) => {
                            e.stopPropagation();
                            handleRemoveWorkspace(ws.path);
                          }}
                        >
                          ✕
                        </button>
                      )}
                    </div>
                  );
                })}
              </div>
              
              <button 
                className="workspace-tab-add-btn" 
                onClick={handleAddWorkspace}
                title="Add Workspace"
              >
                <svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2.5">
                  <line x1="12" y1="5" x2="12" y2="19"></line>
                  <line x1="5" y1="12" x2="19" y2="12"></line>
                </svg>
              </button>
            </div>
          )}

          {/* Responsive Left Sidebar */}
          <aside className={`sidebar-container ${sidebarMobileOpen ? 'open' : ''}`}>
            {/* Sidebar Rail */}
            <div className="sidebar-rail">
              <button className={`rail-btn ${activeSidebarTab === 'explorer' ? 'active' : ''}`} onClick={() => setActiveSidebarTab('explorer')} title="File Explorer">
                <Icon name="folder" size={19} />
              </button>
              <button className={`rail-btn ${activeSidebarTab === 'git' ? 'active' : ''}`} onClick={() => setActiveSidebarTab('git')} title="Source Control">
                <Icon name="git" size={19} />
              </button>
              <button className={`rail-btn ${activeSidebarTab === 'sessions' ? 'active' : ''}`} onClick={() => setActiveSidebarTab('sessions')} title="Sessions">
                <Icon name="monitor" size={19} />
              </button>
            </div>

            {/* Sidebar Active Panel content */}
            <div className="sidebar-panel">
              {activeSidebarTab === 'explorer' && (
                <div className="sidebar-content active" id="tab-explorer">
                  <div className="sidebar-header">
                    <h4>Explorer</h4>
                  </div>
                  <ExplorerTab onOpenFile={(p) => { setSidebarMobileOpen(false); openFileInEditor(p); }} />
                </div>
              )}

              {activeSidebarTab === 'git' && (
                <div className="sidebar-content active" id="tab-git">
                  <GitTab />
                </div>
              )}

              {activeSidebarTab === 'sessions' && (
                <div className="sidebar-content active" id="tab-sessions">
                  <div className="sidebar-header" style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center' }}>
                    <h4>Sessions</h4>
                    <button className="btn btn-accent btn-sm" onClick={async () => {
                      try {
                        const res = await callRpc('pty.spawn', { cwd: activeWorkspacePath || '.' });
                        checkConnection();
                        attachPtyToWorkspace(res.pty_id);
                      } catch (err) {
                        alert(err.message);
                      }
                    }}><Icon name="plus" size={13} /> Terminal</button>
                  </div>
                  <div className="sessions-list" style={{ padding: '8px', overflowY: 'auto', flex: 1 }}>
                    <div className="sessions-section-head">
                      <span>Agent chats</span>
                      <button className="btn btn-accent btn-sm" onClick={() => { newChatTab(); setSidebarMobileOpen(false); }}><Icon name="plus" size={13} /> Chat</button>
                    </div>
                    {chats.length === 0 && <div className="sessions-placeholder sessions-placeholder-sm">No agent chats yet.</div>}
                    {chats.map((c) => {
                      const isAttached = rootNode ? getAllLeaves(rootNode).some((leaf) => leaf.tabs.some((t) => t.type === 'chat' && t.data.chatId === c.chat_id)) : false;
                      return (
                        <div key={c.chat_id} className={`session-card ${isAttached ? 'active' : ''}`}>
                          <div className="session-card-header">
                            <span className="session-id">{AGENT_ICON[c.agent] || '✦'} {c.title || c.agent_label}</span>
                            <span className="session-size">{c.agent_label}</span>
                          </div>
                          <div className="session-cwd" title={c.cwd}>{c.cwd}</div>
                          <div className="session-details" style={{ margin: '6px 0', display: 'flex', gap: '4px', flexWrap: 'wrap' }}>
                            <span className={`badge chat-badge-${c.status}`}>{CHAT_STATUS_LABEL[c.status] || c.status}</span>
                            {attention[c.chat_id] && <span className={`badge attention-badge attention-${attention[c.chat_id]}`}>{ATTENTION_LABEL[attention[c.chat_id]]}</span>}
                            {c.model && <span className="badge badge-muted">{c.model}</span>}
                            {isAttached && <span className="badge badge-success">Open here</span>}
                          </div>
                          <div className="session-card-footer" style={{ display: 'flex', gap: '6px' }}>
                            {!isAttached && (
                              <button className="btn btn-primary btn-sm attach-btn" onClick={() => { attachChatToWorkspace(c.chat_id); setSidebarMobileOpen(false); }}>Open</button>
                            )}
                            <button className="btn btn-secondary btn-sm close-btn action-btn-danger" onClick={() => endChat(c)}>{c.exited ? 'Remove' : 'End'}</button>
                          </div>
                        </div>
                      );
                    })}
                    <div className="sessions-section-head"><span>Terminals</span></div>
                    {sortedSessions.length === 0 ? (
                      <div className="sessions-placeholder">No sessions running on the server.</div>
                    ) : (
                      sortedSessions.map(s => {
                        const isAttached = rootNode ? getAllLeaves(rootNode).some(leaf => leaf.tabs.some(t => t.type === 'terminal' && t.data.ptyId === s.pty_id)) : false;
                        const statusObj = ptyStatus[s.pty_id] || {};
                        const runningAgent = statusObj.runningAgent || s.running_agent;
                        const lastEvent = statusObj.lastEvent || s.last_event;
                        const viewers = s.viewers || 0;

                        return (
                          <div key={s.pty_id} className={`session-card ${isAttached ? 'active' : ''}`}>
                            <div className="session-card-header">
                              <span className="session-id">Terminal {shortPtyId(s.pty_id)}</span>
                              <span className="session-size">{s.cols}x{s.rows}</span>
                            </div>
                            <div className="session-cwd" title={s.cwd}>{s.cwd}</div>
                            <div className="session-details" style={{ margin: '6px 0', display: 'flex', gap: '4px', flexWrap: 'wrap' }}>
                              {s.exited && <span className="badge badge-muted">Exited</span>}
                              {attention[s.pty_id] && <span className={`badge attention-badge attention-${attention[s.pty_id]}`}>{ATTENTION_LABEL[attention[s.pty_id]]}</span>}
                              {runningAgent && <span className="badge badge-primary">{runningAgent}</span>}
                              {lastEvent && <span className="badge badge-muted">{lastEvent}</span>}
                              <span className="badge badge-muted">{viewers === 0 ? 'Detached' : `${viewers} viewing`}</span>
                              {isAttached && <span className="badge badge-success">Open here</span>}
                              {s.cwd !== activeWorkspacePath && <span className="badge badge-muted">Other folder</span>}
                            </div>
                            <div className="session-card-footer" style={{ display: 'flex', gap: '6px' }}>
                              {!isAttached && (
                                <button className="btn btn-primary btn-sm attach-btn" onClick={() => { attachPtyToWorkspace(s.pty_id); setSidebarMobileOpen(false); }}>Open</button>
                              )}
                              <button className="btn btn-secondary btn-sm close-btn action-btn-danger" onClick={() => endSession(s)}>{s.exited ? 'Remove' : 'End'}</button>
                            </div>
                          </div>
                        );
                      })
                    )}
                  </div>
                </div>
              )}
            </div>
          </aside>

          {/* Sidebar drawer backdrop (only visible on mobile layout) */}
          {sidebarMobileOpen && (
            <div className="sidebar-backdrop active" id="sidebar-backdrop" onClick={() => setSidebarMobileOpen(false)} />
          )}

          {/* Core Panel layout/splits viewport */}
          <div id="workspace-root" className="workspace-viewport">
            {!rootNode ? (
              <div className="empty-state">
                <div className="empty-content">
                  <div className="empty-mark"><GhostLogo size={28} /></div>
                  <h3>Your workspace is empty</h3>
                  <p>Open a terminal or start a chat with a coding agent. Split panels to build any layout you like.</p>
                  <div className="empty-actions">
                    <button className="btn btn-accent btn-lg" onClick={spawnRootTerminal}><Icon name="terminal" size={15} /> New terminal</button>
                    <button className="btn btn-secondary btn-lg" onClick={() => newChatTab()}><Icon name="sparkle" size={15} /> New agent chat</button>
                  </div>
                </div>
              </div>
            ) : isMobile ? (
              // Mobile responsive tabbed panel view showing ALL tabs across ALL panels
              <div className="mobile-workspace-wrapper">
                <div className="mobile-tab-bar-wrap">
                  <div className="mobile-tab-bar" role="tablist" aria-label="Workspace tabs">
                    {allMobileTabs.map(({ leafId, tabIndex, tab, isActive, key }) => {
                      const activePtyId = tab.type === 'terminal' ? tab.data.ptyId : null;
                      const statusObj = activePtyId ? ptyStatus[activePtyId] || {} : {};
                      const runningAgent = statusObj.runningAgent;
                      const lastEvent = statusObj.lastEvent;

                      return (
                        <div
                          key={key}
                          role="tab"
                          aria-selected={isActive}
                          className={`mobile-tab ${isActive ? 'active' : ''}`}
                          onClick={() => {
                            setActiveMobileNodeId(leafId);
                            setActivePanelId(leafId);
                            handleTabChange(leafId, tabIndex);
                          }}
                        >
                          <span className="mobile-tab-icon" aria-hidden="true">{tab.type === 'chat' ? (chatInTerminal(tab) ? getTabIcon('terminal') : (AGENT_ICON[tab.data.agent] || getTabIcon('chat'))) : getTabIcon(tab.type)}</span>
                          {tabTarget(tab) && attention[tabTarget(tab)] && (
                            <span className={`attention-dot attention-${attention[tabTarget(tab)]}`} title={ATTENTION_LABEL[attention[tabTarget(tab)]]} />
                          )}
                          <span className="mobile-tab-title">{tab.title}</span>
                          {runningAgent && <span className="badge badge-primary mobile-tab-badge">{runningAgent}</span>}
                          {lastEvent && <span className="badge mobile-tab-badge mobile-tab-badge-muted">{lastEvent}</span>}
                          <button
                            type="button"
                            className="mobile-tab-close"
                            aria-label={`Close ${tab.title}`}
                            onClick={(e) => {
                              e.stopPropagation();
                              handleCloseTab(leafId, tabIndex);
                            }}
                          >
                            ✕
                          </button>
                        </div>
                      );
                    })}
                  </div>
                  <div className="mobile-tab-add-wrap">
                    <button
                      type="button"
                      className="mobile-tab-add"
                      aria-label="Add tab"
                      aria-expanded={mobileAddMenuOpen}
                      onClick={() => setMobileAddMenuOpen(prev => !prev)}
                    >
                      <Icon name="plus" size={18} />
                    </button>
                  </div>
                  {mobileAddMenuOpen && (
                    <>
                      <div className="mobile-sheet-backdrop" onClick={() => setMobileAddMenuOpen(false)} />
                      <div className="mobile-add-tab-menu" role="menu">
                        <button
                          type="button"
                          role="menuitem"
                          className="mobile-add-tab-item"
                          onClick={() => {
                            setMobileAddMenuOpen(false);
                            if (activeMobileTargetId) {
                              setActiveMobileNodeId(activeMobileTargetId);
                              setActivePanelId(activeMobileTargetId);
                              handleAddTab(activeMobileTargetId, 'terminal');
                            } else {
                              spawnRootTerminal();
                            }
                          }}
                        >
                          <span><Icon name="terminal" size={16} /></span> Terminal
                        </button>
                        <button
                          type="button"
                          role="menuitem"
                          className="mobile-add-tab-item"
                          onClick={() => {
                            setMobileAddMenuOpen(false);
                            newChatTab();
                          }}
                        >
                          <span><Icon name="sparkle" size={16} /></span> Agent Chat
                        </button>
                        <button
                          type="button"
                          role="menuitem"
                          className="mobile-add-tab-item"
                          onClick={() => {
                            setMobileAddMenuOpen(false);
                            if (activeMobileTargetId) {
                              setActiveMobileNodeId(activeMobileTargetId);
                              setActivePanelId(activeMobileTargetId);
                              handleAddTab(activeMobileTargetId, 'explorer');
                            }
                          }}
                        >
                          <span><Icon name="folder" size={16} /></span> Explorer
                        </button>
                        <button
                          type="button"
                          role="menuitem"
                          className="mobile-add-tab-item"
                          onClick={() => {
                            setMobileAddMenuOpen(false);
                            if (activeMobileTargetId) {
                              setActiveMobileNodeId(activeMobileTargetId);
                              setActivePanelId(activeMobileTargetId);
                              handleAddTab(activeMobileTargetId, 'git');
                            }
                          }}
                        >
                          <span><Icon name="git" size={16} /></span> Git Status
                        </button>
                        <button
                          type="button"
                          role="menuitem"
                          className="mobile-add-tab-item"
                          onClick={() => {
                            setMobileAddMenuOpen(false);
                            if (activeMobileTargetId) {
                              setActiveMobileNodeId(activeMobileTargetId);
                              setActivePanelId(activeMobileTargetId);
                              handleAddTab(activeMobileTargetId, 'browser');
                            }
                          }}
                        >
                          <span><Icon name="globe" size={16} /></span> Browser
                        </button>
                        <button
                          type="button"
                          role="menuitem"
                          className="mobile-add-tab-item"
                          onClick={() => {
                            setMobileAddMenuOpen(false);
                            if (activeMobileTargetId) {
                              setActiveMobileNodeId(activeMobileTargetId);
                              setActivePanelId(activeMobileTargetId);
                              handleAddTab(activeMobileTargetId, 'diagnostics');
                            }
                          }}
                        >
                          <span><Icon name="alert" size={16} /></span> Diagnostics
                        </button>
                      </div>
                    </>
                  )}
                </div>
                <div className="panel-content mobile-panel-content">
                  {activeMobileTab ? (
                    <TabContentRenderer
                      tab={activeMobileTab}
                      nodeId={activeMobileNodeId}
                      onOpenFile={openFileInEditor}
                    />
                  ) : (
                    <div className="sessions-placeholder">No active tabs. Tap + to add.</div>
                  )}
                </div>
              </div>
            ) : (
              // Desktop multi-panel split view
              <WorkspaceNode
                node={rootNode}
                activePanelId={activePanelId}
                setActivePanelId={setActivePanelId}
                onSplit={handleSplitPanel}
                onClosePanel={handleClosePanel}
                onTabChange={handleTabChange}
                onAddTab={handleAddTab}
                onCloseTab={handleCloseTab}
                onOpenFile={openFileInEditor}
              />
            )}
          </div>
        </main>
        <Toasts
          toasts={toasts}
          onDismiss={dismissToast}
          onOpen={(t) => {
            dismissToast(t.id);
            if (t.chat_id) openChatRef.current(t.chat_id);
            else openPtyRef.current(t.pty_id);
          }}
        />
        {folderPickerOpen && (
          <FolderPicker
            callRpc={callRpc}
            startPath={activeWorkspacePath}
            existingPaths={workspaces.map(w => w.path)}
            onPick={addWorkspace}
            onClose={() => setFolderPickerOpen(false)}
          />
        )}
      </div>
    </WorkspaceContext.Provider>
  );
}

export default App;
