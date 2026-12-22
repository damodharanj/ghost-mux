import React, { useEffect, useRef, useState } from 'react';

const parentOf = (path) => {
  const trimmed = path.replace(/\/+$/, '');
  const i = trimmed.lastIndexOf('/');
  return i > 0 ? trimmed.slice(0, i) : '/';
};

// Shows a path with the home folder as `~`, so long paths fit on a phone.
const tildify = (path, home) =>
  home && (path === home || path.startsWith(home + '/')) ? '~' + path.slice(home.length) : path;

/**
 * Picks a folder on the server to add as a workspace: tap through folders,
 * or type a path (`~` works). Can also create a folder where you are.
 */
export default function FolderPicker({ callRpc, startPath, existingPaths = [], onPick, onClose }) {
  const [listing, setListing] = useState(null); // result of fs.browse
  const [typed, setTyped] = useState('');
  const [filter, setFilter] = useState('');
  const [showHidden, setShowHidden] = useState(false);
  const [newName, setNewName] = useState(null); // null: not creating a folder
  const [error, setError] = useState('');
  const [busy, setBusy] = useState(false);
  const listRef = useRef(null);

  const open = async (path, { hidden = showHidden } = {}) => {
    setBusy(true);
    try {
      const result = await callRpc('fs.browse', { path, hidden });
      setListing(result);
      setTyped(tildify(result.path, result.home));
      setFilter('');
      setError('');
      listRef.current?.scrollTo(0, 0);
      return true;
    } catch (err) {
      setError(err.message);
      return false;
    } finally {
      setBusy(false);
    }
  };

  useEffect(() => {
    // Start next to the current workspace, where other projects usually are.
    (async () => {
      if (startPath && (await open(parentOf(startPath)))) return;
      await open('~');
    })();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  useEffect(() => {
    const onKey = (e) => { if (e.key === 'Escape') onClose(); };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [onClose]);

  const pick = async (path) => {
    setBusy(true);
    try {
      await onPick(path);
    } catch (err) {
      setError(err.message);
      setBusy(false);
    }
  };

  const createHere = async () => {
    const name = (newName || '').trim();
    if (!name) return;
    if (name.includes('/')) {
      setError('A folder name can’t contain “/”.');
      return;
    }
    setBusy(true);
    try {
      const path = `${listing.path.replace(/\/+$/, '')}/${name}`;
      await callRpc('fs.create_dir', { path });
      setNewName(null);
      await open(path);
    } catch (err) {
      setError(err.message);
      setBusy(false);
    }
  };

  const here = listing?.path;
  const alreadyAdded = here && existingPaths.includes(here);
  const needle = filter.trim().toLowerCase();
  const entries = (listing?.entries || []).filter((e) => !needle || e.name.toLowerCase().includes(needle));
  const hereName = here ? (here === '/' ? '/' : here.split('/').filter(Boolean).pop()) : '';

  return (
    <div className="gm-modal-backdrop" onClick={onClose}>
      <div className="gm-modal folder-picker" role="dialog" aria-modal="true" aria-labelledby="folder-picker-title" onClick={(e) => e.stopPropagation()}>
        <div className="gm-modal-header">
          <h2 id="folder-picker-title">Add a workspace folder</h2>
          <button type="button" className="gm-icon-btn" aria-label="Close" onClick={onClose}>✕</button>
        </div>

        <form
          className="folder-picker-path"
          onSubmit={(e) => { e.preventDefault(); if (typed.trim()) open(typed.trim()); }}
        >
          <input
            className="folder-picker-input"
            value={typed}
            onChange={(e) => setTyped(e.target.value)}
            placeholder="~/projects/my-app"
            autoCapitalize="off"
            autoCorrect="off"
            spellCheck={false}
            enterKeyHint="go"
            aria-label="Folder path"
          />
          <button type="submit" className="btn btn-secondary btn-sm" disabled={busy}>Go</button>
        </form>

        <div className="folder-picker-nav">
          <button type="button" className="btn btn-secondary btn-sm" disabled={busy || !listing?.parent} onClick={() => open(listing.parent)}>↑ Up</button>
          <button type="button" className="btn btn-secondary btn-sm" disabled={busy} onClick={() => open('~')}>⌂ Home</button>
          <input
            className="folder-picker-input folder-picker-filter"
            value={filter}
            onChange={(e) => setFilter(e.target.value)}
            placeholder="Filter"
            autoCapitalize="off"
            autoCorrect="off"
            spellCheck={false}
            aria-label="Filter folders"
          />
        </div>

        {error && <div className="gm-message folder-picker-error">{error}</div>}

        <ul className="folder-picker-list" ref={listRef} aria-busy={busy}>
          {listing && entries.length === 0 && (
            <li className="gm-muted folder-picker-empty">{needle ? 'No folders match.' : 'No folders here.'}</li>
          )}
          {entries.map((entry) => (
            <li key={entry.path}>
              <button type="button" className="folder-picker-entry" disabled={busy} onClick={() => open(entry.path)}>
                <span className="folder-picker-icon">{entry.is_git ? '⎇' : '📁'}</span>
                <span className="folder-picker-name">{entry.name}</span>
                {entry.is_git && <span className="gm-pill folder-picker-badge">git</span>}
                {existingPaths.includes(entry.path) && <span className="gm-pill gm-pill-on folder-picker-badge">added</span>}
                <span className="folder-picker-chevron">›</span>
              </button>
            </li>
          ))}
        </ul>

        <div className="folder-picker-tools">
          {newName === null ? (
            <button type="button" className="btn-text" disabled={busy || !listing} onClick={() => { setNewName(''); setError(''); }}>+ New folder here</button>
          ) : (
            <form className="folder-picker-path" onSubmit={(e) => { e.preventDefault(); createHere(); }}>
              <input
                className="folder-picker-input"
                value={newName}
                onChange={(e) => setNewName(e.target.value)}
                placeholder="New folder name"
                autoFocus
                autoCapitalize="off"
                autoCorrect="off"
                spellCheck={false}
                enterKeyHint="done"
                aria-label="New folder name"
              />
              <button type="submit" className="btn btn-secondary btn-sm" disabled={busy || !newName.trim()}>Create</button>
              <button type="button" className="btn-text" onClick={() => setNewName(null)}>Cancel</button>
            </form>
          )}
          <label className="folder-picker-hidden">
            <input
              type="checkbox"
              checked={showHidden}
              onChange={(e) => { setShowHidden(e.target.checked); if (here) open(here, { hidden: e.target.checked }); }}
            />
            Hidden folders
          </label>
        </div>

        <div className="gm-modal-actions folder-picker-actions">
          <span className="folder-picker-current" title={here || ''}>
            {here ? tildify(here, listing.home) : '…'}
            {listing?.is_git && <span className="gm-pill folder-picker-badge">git</span>}
          </span>
          <button type="button" className="btn btn-secondary btn-sm" onClick={onClose}>Cancel</button>
          <button
            type="button"
            className="btn btn-accent btn-sm"
            disabled={busy || !here || alreadyAdded}
            onClick={() => pick(here)}
          >
            {alreadyAdded ? 'Already added' : `Add “${hereName}”`}
          </button>
        </div>
      </div>
    </div>
  );
}
