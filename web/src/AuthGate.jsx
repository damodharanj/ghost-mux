// Login / unlock in front of the app, plus the "Security & notifications" dialog.

import React, { useCallback, useEffect, useRef, useState } from 'react';
import App from './App.jsx';
import { reconnectAllSessions } from './terminalSession';
import {
  UNAUTHORIZED_EVENT,
  authStatus,
  autoLockMinutes,
  deletePasskey,
  deviceName,
  disablePush,
  enablePush,
  isIos,
  isStandalone,
  listPasskeys,
  loginWithKey,
  logout,
  passkeyUnavailableReason,
  passkeysOnThisDevice,
  pushState,
  pushUnavailableReason,
  registerPasskey,
  registerServiceWorker,
  setAutoLockMinutes,
  testPush,
  unlockWithPasskey,
} from './security';

const OFFER_DISMISSED = 'ghost_mux_biometric_offer_dismissed';

// Captured as early as possible: Chrome fires it once, shortly after load.
let deferredInstall = null;
const installListeners = new Set();
window.addEventListener('beforeinstallprompt', (e) => {
  e.preventDefault();
  deferredInstall = e;
  installListeners.forEach((fn) => fn());
});
window.addEventListener('appinstalled', () => {
  deferredInstall = null;
  installListeners.forEach((fn) => fn());
});

const errorText = (err) => {
  if (err?.name === 'NotAllowedError') return 'Cancelled, or the device did not confirm it was you.';
  if (err?.name === 'InvalidStateError') return 'This device already has a passkey for this server.';
  return err?.message || String(err);
};

const Logo = ({ size = 40 }) => (
  <svg width={size} height={size} viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round">
    <path d="M9 10h.01" />
    <path d="M15 10h.01" />
    <path d="M10 13a2 2 0 0 0 4 0" />
    <path d="M12 2a8 8 0 0 0-8 8v12l3-3 2.5 2.5L12 19l2.5 2.5L17 19l3 3V10a8 8 0 0 0-8-8z" />
  </svg>
);

function LoginScreen({ locked, passkeyCount, onUnlocked }) {
  const [key, setKey] = useState('');
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');
  const [biometricReason, setBiometricReason] = useState(undefined);
  const [showKey, setShowKey] = useState(false);

  useEffect(() => {
    passkeyUnavailableReason().then(setBiometricReason);
  }, []);

  const canUsePasskey = biometricReason === null && passkeyCount > 0;
  const preferPasskey = canUsePasskey && passkeysOnThisDevice().length > 0;

  const run = async (fn, method) => {
    setBusy(true);
    setError('');
    try {
      await fn();
      onUnlocked(method);
    } catch (err) {
      setError(errorText(err));
    } finally {
      setBusy(false);
    }
  };

  const submitKey = (e) => {
    e.preventDefault();
    if (!key.trim()) return;
    run(() => loginWithKey(key.trim()), 'key');
  };

  return (
    <div className="auth-screen" role="dialog" aria-modal="true" aria-labelledby="auth-title">
      <div className="auth-card">
        <div className="auth-logo"><Logo /></div>
        <h1 id="auth-title">{locked ? 'Ghost-mux is locked' : 'Sign in to Ghost-mux'}</h1>
        <p className="auth-sub">
          {preferPasskey
            ? 'Confirm it’s you to continue.'
            : 'Enter the access key printed in the ghost-mux-server console.'}
        </p>

        {canUsePasskey && (
          <button
            type="button"
            className="btn btn-accent auth-primary"
            disabled={busy}
            onClick={() => run(unlockWithPasskey, 'passkey')}
          >
            {busy ? 'Waiting…' : 'Unlock with Face ID / fingerprint'}
          </button>
        )}

        {(!preferPasskey || showKey) ? (
          <form onSubmit={submitKey} className="auth-form">
            <label htmlFor="auth-key" className="auth-label">Access key</label>
            <input
              id="auth-key"
              className="auth-input"
              type="password"
              autoComplete="current-password"
              autoCapitalize="off"
              autoCorrect="off"
              spellCheck={false}
              value={key}
              onChange={(e) => setKey(e.target.value)}
              placeholder="Paste the key"
              autoFocus={!canUsePasskey}
            />
            <button type="submit" className={`btn ${canUsePasskey ? 'btn-secondary' : 'btn-accent'} auth-primary`} disabled={busy || !key.trim()}>
              {busy && !canUsePasskey ? 'Checking…' : 'Sign in'}
            </button>
          </form>
        ) : (
          <button type="button" className="btn-text auth-alt" onClick={() => setShowKey(true)}>Use the access key instead</button>
        )}

        {error && <div className="auth-error" role="alert">{error}</div>}
        {passkeyCount > 0 && biometricReason && (
          <div className="auth-hint">Biometric unlock isn’t available here: {biometricReason}</div>
        )}
      </div>
    </div>
  );
}

function BiometricOffer({ onClose }) {
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');
  const enroll = async () => {
    setBusy(true);
    setError('');
    try {
      await registerPasskey();
      setAutoLockMinutes(autoLockMinutes());
      onClose(true);
    } catch (err) {
      setError(errorText(err));
    } finally {
      setBusy(false);
    }
  };
  return (
    <div className="gm-modal-backdrop">
      <div className="gm-modal gm-modal-small" role="dialog" aria-modal="true" aria-labelledby="bio-title">
        <h2 id="bio-title">Unlock with Face ID or fingerprint?</h2>
        <p className="gm-muted">
          Next time, confirm it’s you on this {deviceName()} instead of typing the access key.
          Ghost-mux will also lock after 5 minutes in the background (change this in Settings).
        </p>
        {error && <div className="auth-error" role="alert">{error}</div>}
        <div className="gm-modal-actions">
          <button type="button" className="btn btn-secondary" onClick={() => {
            localStorage.setItem(OFFER_DISMISSED, '1');
            onClose(false);
          }}>Not now</button>
          <button type="button" className="btn btn-accent" disabled={busy} onClick={enroll}>{busy ? 'Waiting…' : 'Turn on'}</button>
        </div>
      </div>
    </div>
  );
}

const LOCK_CHOICES = [
  { label: 'Immediately', value: 0 },
  { label: 'After 1 minute', value: 1 },
  { label: 'After 5 minutes', value: 5 },
  { label: 'After 15 minutes', value: 15 },
  { label: 'After 1 hour', value: 60 },
  { label: 'Never', value: null },
];

function SettingsDialog({ authEnabled, onClose, onLock, onSignedOut }) {
  const [push, setPush] = useState('loading');
  const [pushMessage, setPushMessage] = useState('');
  const [passkeys, setPasskeys] = useState([]);
  const [passkeyReason, setPasskeyReason] = useState(undefined);
  const [passkeyMessage, setPasskeyMessage] = useState('');
  const [lockMinutes, setLockMinutes] = useState(autoLockMinutes());
  const [busy, setBusy] = useState('');
  const [, setInstallTick] = useState(0);
  const here = passkeysOnThisDevice();

  const refreshPush = useCallback(() => {
    pushState().then(setPush).catch((err) => {
      setPush('off');
      setPushMessage(errorText(err));
    });
  }, []);
  const refreshPasskeys = useCallback(() => {
    if (authEnabled) listPasskeys().then(setPasskeys).catch(() => setPasskeys([]));
  }, [authEnabled]);

  useEffect(() => {
    refreshPush();
    refreshPasskeys();
    passkeyUnavailableReason().then(setPasskeyReason);
    const update = () => setInstallTick((n) => n + 1);
    installListeners.add(update);
    return () => installListeners.delete(update);
  }, [refreshPush, refreshPasskeys]);

  const act = async (name, fn, setMessage) => {
    setBusy(name);
    setMessage('');
    try {
      const message = await fn();
      if (message) setMessage(message);
    } catch (err) {
      setMessage(errorText(err));
    } finally {
      setBusy('');
    }
  };

  const pushReason = pushUnavailableReason();
  const hasPasskeyHere = passkeys.some((p) => here.includes(p.id));

  return (
    <div className="gm-modal-backdrop" onClick={onClose}>
      <div className="gm-modal" role="dialog" aria-modal="true" aria-labelledby="settings-title" onClick={(e) => e.stopPropagation()}>
        <div className="gm-modal-header">
          <h2 id="settings-title">Security &amp; notifications</h2>
          <button type="button" className="gm-icon-btn" aria-label="Close" onClick={onClose}>✕</button>
        </div>

        <section className="gm-section">
          <h3>Agent notifications</h3>
          <p className="gm-muted">Get a notification on this device when an agent in any terminal finishes or needs your input, even when Ghost-mux is closed.</p>
          {pushReason ? (
            <div className="auth-hint">{pushReason}</div>
          ) : push === 'denied' ? (
            <div className="auth-hint">Notifications are blocked for this site. Allow them in the browser or system settings, then come back.</div>
          ) : (
            <div className="gm-row">
              <span className={`gm-pill ${push === 'on' ? 'gm-pill-on' : ''}`}>{push === 'on' ? 'On' : push === 'loading' ? '…' : 'Off'}</span>
              {push === 'on' ? (
                <>
                  <button type="button" className="btn btn-secondary btn-sm" disabled={!!busy} onClick={() => act('test', async () => { await testPush(); return 'Test sent. It should arrive in a few seconds.'; }, setPushMessage)}>Send test</button>
                  <button type="button" className="btn btn-secondary btn-sm" disabled={!!busy} onClick={() => act('push', async () => { await disablePush(); refreshPush(); }, setPushMessage)}>Turn off</button>
                </>
              ) : (
                <button type="button" className="btn btn-accent btn-sm" disabled={!!busy || push === 'loading'} onClick={() => act('push', async () => { await enablePush(); refreshPush(); return 'Notifications are on for this device.'; }, setPushMessage)}>
                  {busy === 'push' ? 'Enabling…' : 'Turn on'}
                </button>
              )}
            </div>
          )}
          {pushMessage && <div className="gm-message">{pushMessage}</div>}
        </section>

        {authEnabled && (
          <section className="gm-section">
            <h3>Face ID / fingerprint unlock</h3>
            {passkeyReason ? (
              <div className="auth-hint">{passkeyReason}</div>
            ) : (
              <>
                <p className="gm-muted">Passkeys stay on your devices; the server only keeps their public keys.</p>
                <ul className="gm-list">
                  {passkeys.length === 0 && <li className="gm-muted">No passkeys yet.</li>}
                  {passkeys.map((p) => (
                    <li key={p.id}>
                      <span>
                        {p.name}{here.includes(p.id) && <span className="gm-pill gm-pill-on gm-pill-inline">this device</span>}
                        <span className="gm-muted gm-small"> · {p.rp_id} · added {new Date(p.created_at * 1000).toLocaleDateString()}</span>
                      </span>
                      <button type="button" className="btn-text" disabled={!!busy} onClick={() => {
                        if (!confirm(`Remove the passkey “${p.name}”? That device will need the access key again.`)) return;
                        act('del', async () => { await deletePasskey(p.id); refreshPasskeys(); }, setPasskeyMessage);
                      }}>Remove</button>
                    </li>
                  ))}
                </ul>
                {!hasPasskeyHere && (
                  <button type="button" className="btn btn-accent btn-sm" disabled={!!busy} onClick={() => act('reg', async () => { await registerPasskey(); refreshPasskeys(); return 'Biometric unlock is on for this device.'; }, setPasskeyMessage)}>
                    {busy === 'reg' ? 'Waiting…' : `Add this ${deviceName()}`}
                  </button>
                )}
              </>
            )}
            {passkeyMessage && <div className="gm-message">{passkeyMessage}</div>}

            <div className="gm-row gm-row-spaced">
              <label htmlFor="auto-lock">Lock when in the background</label>
              <select
                id="auto-lock"
                className="gm-select"
                value={lockMinutes === null ? 'never' : String(lockMinutes)}
                disabled={!hasPasskeyHere}
                onChange={(e) => {
                  const value = e.target.value === 'never' ? null : Number(e.target.value);
                  setAutoLockMinutes(value);
                  setLockMinutes(value);
                }}
              >
                {LOCK_CHOICES.map((c) => (
                  <option key={c.label} value={c.value === null ? 'never' : String(c.value)}>{c.label}</option>
                ))}
              </select>
            </div>
            {!hasPasskeyHere && <div className="gm-muted gm-small">Auto-lock is available once this device can unlock with a passkey.</div>}
          </section>
        )}

        {!isStandalone() && (
          <section className="gm-section">
            <h3>Install</h3>
            {deferredInstall ? (
              <button type="button" className="btn btn-accent btn-sm" onClick={async () => {
                const prompt = deferredInstall;
                deferredInstall = null;
                prompt.prompt();
                await prompt.userChoice.catch(() => {});
                setInstallTick((n) => n + 1);
              }}>Install Ghost-mux app</button>
            ) : isIos() ? (
              <p className="gm-muted">In Safari, tap Share, then <strong>Add to Home Screen</strong>.</p>
            ) : !window.isSecureContext ? (
              <p className="gm-muted">Installing needs an HTTPS address.</p>
            ) : (
              <p className="gm-muted">Use your browser’s menu: <strong>Install app</strong> or <strong>Add to Home screen</strong>.</p>
            )}
          </section>
        )}

        {authEnabled && (
          <div className="gm-modal-actions">
            {hasPasskeyHere && <button type="button" className="btn btn-secondary" onClick={onLock}>Lock now</button>}
            <button type="button" className="btn btn-secondary action-btn-danger" onClick={async () => {
              await logout().catch(() => {});
              onSignedOut();
            }}>Sign out</button>
          </div>
        )}
      </div>
    </div>
  );
}

export default function AuthGate() {
  // checking → login | ready; 'offline' when the server can't be reached at all.
  const [phase, setPhase] = useState('checking');
  const [status, setStatus] = useState(null);
  const [everUnlocked, setEverUnlocked] = useState(false);
  const [offerBiometric, setOfferBiometric] = useState(false);
  const [settingsOpen, setSettingsOpen] = useState(false);
  const hiddenAt = useRef(null);
  const statusRef = useRef(null);
  statusRef.current = status;

  const refresh = useCallback(async () => {
    try {
      const s = await authStatus();
      setStatus(s);
      if (s.authenticated) {
        setPhase('ready');
        setEverUnlocked(true);
        reconnectAllSessions();
      } else {
        setPhase('login');
      }
    } catch {
      // Server unreachable: show the app (it reports being disconnected).
      setPhase((p) => (p === 'login' ? p : 'offline'));
    }
  }, []);

  // First load: a `#key=` link (printed by the server) signs in directly.
  useEffect(() => {
    registerServiceWorker();
    const match = location.hash.match(/key=([^&]+)/);
    (async () => {
      if (match) {
        history.replaceState(null, '', location.pathname + location.search);
        await loginWithKey(decodeURIComponent(match[1])).catch(() => {});
      }
      await refresh();
    })();
  }, [refresh]);

  // Any request turned away (expired session, signed out elsewhere) shows the login.
  useEffect(() => {
    let timer = null;
    const onUnauthorized = () => {
      clearTimeout(timer);
      timer = setTimeout(refresh, 200);
    };
    window.addEventListener(UNAUTHORIZED_EVENT, onUnauthorized);
    return () => {
      clearTimeout(timer);
      window.removeEventListener(UNAUTHORIZED_EVENT, onUnauthorized);
    };
  }, [refresh]);

  // Auto-lock: after enough time in the background, end the session (so the
  // server enforces it) and ask for Face ID / fingerprint again.
  useEffect(() => {
    const onVisibility = async () => {
      if (document.visibilityState === 'hidden') {
        hiddenAt.current = Date.now();
        return;
      }
      const since = hiddenAt.current;
      hiddenAt.current = null;
      const minutes = autoLockMinutes();
      const s = statusRef.current;
      if (since === null || minutes === null || !s?.enabled || passkeysOnThisDevice().length === 0) return;
      if (Date.now() - since >= minutes * 60000) {
        await logout().catch(() => {});
        setSettingsOpen(false);
        setPhase('login');
      }
    };
    document.addEventListener('visibilitychange', onVisibility);
    return () => document.removeEventListener('visibilitychange', onVisibility);
  }, []);

  const onUnlocked = async (method) => {
    await refresh();
    if (method === 'key' && passkeysOnThisDevice().length === 0 && !localStorage.getItem(OFFER_DISMISSED)) {
      if ((await passkeyUnavailableReason()) === null) setOfferBiometric(true);
    }
  };

  const lockNow = async () => {
    await logout().catch(() => {});
    setSettingsOpen(false);
    setPhase('login');
    refresh();
  };

  const showApp = everUnlocked || phase === 'offline';
  const locked = phase === 'login';

  return (
    <>
      {showApp && (
        <div className={`app-shell ${locked ? 'app-shell-locked' : ''}`} inert={locked ? true : undefined} aria-hidden={locked || undefined}>
          <App onOpenSettings={() => setSettingsOpen(true)} />
        </div>
      )}
      {phase === 'checking' && !showApp && (
        <div className="auth-screen"><div className="auth-logo auth-pulse"><Logo size={48} /></div></div>
      )}
      {locked && <LoginScreen locked={everUnlocked} passkeyCount={status?.passkeys || 0} onUnlocked={onUnlocked} />}
      {!locked && offerBiometric && <BiometricOffer onClose={() => setOfferBiometric(false)} />}
      {!locked && settingsOpen && (
        <SettingsDialog
          authEnabled={Boolean(status?.enabled)}
          onClose={() => setSettingsOpen(false)}
          onLock={lockNow}
          onSignedOut={() => {
            setSettingsOpen(false);
            setEverUnlocked(false);
            setPhase('login');
          }}
        />
      )}
    </>
  );
}
