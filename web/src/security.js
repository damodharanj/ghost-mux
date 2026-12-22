// Login (access key / passkey), Web Push and install helpers for the web UI.
//
// Everything goes to the page's own origin: the session cookie is HttpOnly and
// bound to it, so the browser handles credentials on its own.

const PASSKEYS_HERE = 'ghost_mux_passkeys_here';
const AUTO_LOCK = 'ghost_mux_auto_lock_minutes';

export const UNAUTHORIZED_EVENT = 'ghostmux:unauthorized';

/** Tells the app the server wants a login again (expired session, lock). */
export function reportUnauthorized() {
  window.dispatchEvent(new Event(UNAUTHORIZED_EVENT));
}

async function post(path, body = {}) {
  const response = await fetch(path, {
    method: 'POST',
    credentials: 'same-origin',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(body),
  });
  let data = {};
  try {
    data = await response.json();
  } catch {
    // empty or non-JSON body
  }
  if (!response.ok || data.status === 'error') {
    const err = new Error(data.error || `Request failed (${response.status})`);
    err.status = response.status;
    throw err;
  }
  return data;
}

export async function authStatus() {
  const response = await fetch('/auth/status', { credentials: 'same-origin', cache: 'no-store' });
  if (!response.ok) throw new Error(`Server answered ${response.status}`);
  return response.json();
}

export const loginWithKey = (key) => post('/auth/login', { key });
export const logout = () => post('/auth/logout');

// --- Passkeys (WebAuthn) ---------------------------------------------------

const toBytes = (b64url) => {
  const b64 = b64url.replace(/-/g, '+').replace(/_/g, '/');
  const bin = atob(b64 + '='.repeat((4 - (b64.length % 4)) % 4));
  return Uint8Array.from(bin, (c) => c.charCodeAt(0));
};
const toB64url = (buffer) => {
  let bin = '';
  for (const byte of new Uint8Array(buffer)) bin += String.fromCharCode(byte);
  return btoa(bin).replace(/\+/g, '-').replace(/\//g, '_').replace(/=+$/, '');
};

/** Why biometric unlock can't work here, or null if it can. */
export async function passkeyUnavailableReason() {
  if (!window.isSecureContext) return 'Needs HTTPS (or localhost). Open the server through an HTTPS address, e.g. Tailscale Serve.';
  if (!window.PublicKeyCredential) return 'This browser does not support passkeys.';
  if (/^\d+\.\d+\.\d+\.\d+$/.test(location.hostname)) return 'Passkeys need a host name, not an IP address.';
  try {
    if (!(await PublicKeyCredential.isUserVerifyingPlatformAuthenticatorAvailable())) {
      return 'This device has no Face ID, Touch ID, fingerprint or Windows Hello set up.';
    }
  } catch {
    return 'This browser does not support passkeys.';
  }
  return null;
}

export function passkeysOnThisDevice() {
  try {
    return JSON.parse(localStorage.getItem(PASSKEYS_HERE) || '[]');
  } catch {
    return [];
  }
}

function rememberPasskeyHere(id, add) {
  const ids = new Set(passkeysOnThisDevice());
  if (add) ids.add(id);
  else ids.delete(id);
  localStorage.setItem(PASSKEYS_HERE, JSON.stringify([...ids]));
}

export function deviceName() {
  const ua = navigator.userAgent;
  if (/iPhone/.test(ua)) return 'iPhone';
  if (/iPad/.test(ua) || (/Macintosh/.test(ua) && navigator.maxTouchPoints > 1)) return 'iPad';
  if (/Android/.test(ua)) return 'Android';
  if (/Macintosh/.test(ua)) return 'Mac';
  if (/Windows/.test(ua)) return 'Windows PC';
  return 'This device';
}

export async function registerPasskey(name = deviceName()) {
  const { publicKey } = await post('/auth/passkey/register-options');
  const credential = await navigator.credentials.create({
    publicKey: {
      ...publicKey,
      challenge: toBytes(publicKey.challenge),
      user: { ...publicKey.user, id: toBytes(publicKey.user.id) },
      excludeCredentials: (publicKey.excludeCredentials || []).map((c) => ({ ...c, id: toBytes(c.id) })),
    },
  });
  const id = toB64url(credential.rawId);
  await post('/auth/passkey/register', {
    id,
    name,
    clientDataJSON: toB64url(credential.response.clientDataJSON),
    attestationObject: toB64url(credential.response.attestationObject),
  });
  rememberPasskeyHere(id, true);
  return id;
}

export async function unlockWithPasskey() {
  const { publicKey } = await post('/auth/passkey/login-options');
  const assertion = await navigator.credentials.get({
    publicKey: {
      ...publicKey,
      challenge: toBytes(publicKey.challenge),
      allowCredentials: (publicKey.allowCredentials || []).map((c) => ({ ...c, id: toBytes(c.id) })),
    },
  });
  const id = toB64url(assertion.rawId);
  await post('/auth/passkey/login', {
    id,
    clientDataJSON: toB64url(assertion.response.clientDataJSON),
    authenticatorData: toB64url(assertion.response.authenticatorData),
    signature: toB64url(assertion.response.signature),
  });
  rememberPasskeyHere(id, true);
}

export const listPasskeys = () => post('/auth/passkeys').then((r) => r.passkeys || []);

export async function deletePasskey(id) {
  await post('/auth/passkey/delete', { id });
  rememberPasskeyHere(id, false);
}

/** Minutes in the background before the app locks; null = never. */
export function autoLockMinutes() {
  const raw = localStorage.getItem(AUTO_LOCK);
  if (raw === 'never') return null;
  const n = Number(raw);
  return raw !== null && Number.isFinite(n) ? n : 5;
}

export function setAutoLockMinutes(minutes) {
  localStorage.setItem(AUTO_LOCK, minutes === null ? 'never' : String(minutes));
}

// --- Service worker & Web Push -----------------------------------------------

let registrationPromise = null;

export function registerServiceWorker() {
  if (!('serviceWorker' in navigator) || !window.isSecureContext) return Promise.resolve(null);
  if (!registrationPromise) {
    registrationPromise = navigator.serviceWorker
      .register('/sw.js', { scope: '/' })
      .then(() => navigator.serviceWorker.ready)
      .catch((err) => {
        console.warn('Service worker registration failed', err);
        return null;
      });
  }
  return registrationPromise;
}

export const isIos = () => /iPhone|iPad|iPod/.test(navigator.userAgent) || (/Macintosh/.test(navigator.userAgent) && navigator.maxTouchPoints > 1);
export const isStandalone = () => window.matchMedia('(display-mode: standalone)').matches || navigator.standalone === true;

/** Why push can't work here, or null if it can. */
export function pushUnavailableReason() {
  if (!window.isSecureContext) return 'Needs HTTPS (or localhost).';
  if (isIos() && !isStandalone()) return 'On iPhone and iPad, first add Ghost-mux to your Home Screen (Share → Add to Home Screen), then enable notifications from the installed app.';
  if (!('serviceWorker' in navigator) || !('PushManager' in window) || !('Notification' in window)) {
    return 'This browser does not support push notifications.';
  }
  return null;
}

async function currentSubscription() {
  const registration = await registerServiceWorker();
  return registration ? registration.pushManager.getSubscription() : null;
}

/** 'on' | 'off' | 'denied' | 'unsupported' */
export async function pushState() {
  if (pushUnavailableReason()) return 'unsupported';
  if (Notification.permission === 'denied') return 'denied';
  const subscription = await currentSubscription();
  if (!subscription) return 'off';
  const { subscribed } = await post('/push/config', { endpoint: subscription.endpoint });
  return subscribed ? 'on' : 'off';
}

export async function enablePush() {
  const reason = pushUnavailableReason();
  if (reason) throw new Error(reason);
  const permission = await Notification.requestPermission();
  if (permission !== 'granted') throw new Error('Notifications were not allowed. You can change this in the browser or system settings.');
  const registration = await registerServiceWorker();
  if (!registration) throw new Error('The service worker could not start.');
  const { public_key: publicKey } = await post('/push/config');
  let subscription = await registration.pushManager.getSubscription();
  // A subscription made for a different server key can't be reused.
  const existingKey = subscription?.options?.applicationServerKey;
  if (subscription && existingKey && toB64url(existingKey) !== publicKey) {
    await subscription.unsubscribe();
    subscription = null;
  }
  if (!subscription) {
    subscription = await registration.pushManager.subscribe({
      userVisibleOnly: true,
      applicationServerKey: toBytes(publicKey),
    });
  }
  await post('/push/subscribe', { subscription: subscription.toJSON(), label: deviceName() });
}

export async function disablePush() {
  const subscription = await currentSubscription();
  if (!subscription) return;
  await post('/push/unsubscribe', { endpoint: subscription.endpoint }).catch(() => {});
  await subscription.unsubscribe();
}

export async function testPush() {
  const subscription = await currentSubscription();
  if (!subscription) throw new Error('Notifications are not enabled on this device.');
  await post('/push/test', { endpoint: subscription.endpoint });
}

/** Whether this device gets the server's pushes (so the page needn't notify itself). */
export async function hasPushSubscription() {
  try {
    return Boolean(await currentSubscription()) && Notification.permission === 'granted';
  } catch {
    return false;
  }
}

/** Shows a system notification from the page (used when push isn't set up). */
export async function showLocalNotification(note) {
  if (!('Notification' in window) || Notification.permission !== 'granted') return;
  const registration = await registerServiceWorker();
  const options = {
    body: note.body,
    tag: `ghost-mux-${note.pty_id || note.chat_id}`,
    renotify: true,
    icon: '/icon-192.png',
    data: note.chat_id
      ? { url: `/?chat=${note.chat_id}`, chatId: note.chat_id }
      : { url: `/?pty=${note.pty_id}`, ptyId: note.pty_id },
  };
  if (registration) registration.showNotification(note.title, options);
  else new Notification(note.title, options);
}

export function setAppBadge(count) {
  if (!navigator.setAppBadge) return;
  if (count > 0) navigator.setAppBadge(count).catch(() => {});
  else navigator.clearAppBadge().catch(() => {});
}
