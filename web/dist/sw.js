// Ghost-mux service worker: keeps the app shell available offline (so the
// installed app opens instantly) and shows agent notifications sent by the
// server over Web Push, even when the app is closed.

const CACHE = 'ghost-mux-shell-v1';
const SHELL = ['/', '/app.js', '/style.css', '/manifest.webmanifest', '/icon-192.png', '/icon-512.png', '/apple-touch-icon.png', '/favicon.svg'];
// Never cached: anything that carries session data or needs the server.
const LIVE = /^\/(api|auth|push|hook|ws|events|chat)(\/|$)/;

self.addEventListener('install', (event) => {
  event.waitUntil(
    caches.open(CACHE)
      .then((cache) => cache.addAll(SHELL))
      .catch(() => {})
      .then(() => self.skipWaiting())
  );
});

self.addEventListener('activate', (event) => {
  event.waitUntil(
    caches.keys()
      .then((keys) => Promise.all(keys.filter((k) => k !== CACHE).map((k) => caches.delete(k))))
      .then(() => self.clients.claim())
  );
});

// Network first, so a rebuilt server is picked up right away; the cache is only
// the fallback when the server can't be reached.
self.addEventListener('fetch', (event) => {
  const request = event.request;
  if (request.method !== 'GET') return;
  const url = new URL(request.url);
  if (url.origin !== self.location.origin || LIVE.test(url.pathname)) return;
  const key = request.mode === 'navigate' ? '/' : url.pathname;
  if (!SHELL.includes(key)) return;
  event.respondWith(
    fetch(request)
      .then((response) => {
        if (response.ok) {
          const copy = response.clone();
          caches.open(CACHE).then((cache) => cache.put(key, copy)).catch(() => {});
        }
        return response;
      })
      .catch(() => caches.match(key).then((hit) => hit || Response.error()))
  );
});

// Safari (and installed iOS web apps) may drop the subscription if a push
// doesn't show a notification, so there we always show one.
const ALWAYS_SHOW = /AppleWebKit/.test(self.navigator.userAgent) && !/Chrome|Chromium|Edg|Android/.test(self.navigator.userAgent);

self.addEventListener('push', (event) => {
  let data = {};
  try {
    data = event.data ? event.data.json() : {};
  } catch {
    data = { title: 'Ghost-mux', body: event.data ? event.data.text() : '' };
  }
  event.waitUntil((async () => {
    const windows = await self.clients.matchAll({ type: 'window', includeUncontrolled: true });
    for (const client of windows) client.postMessage({ type: 'push', data });
    // Someone is looking at the app: it shows the alert itself.
    const watching = windows.some((c) => c.visibilityState === 'visible' && c.focused);
    if (watching && !ALWAYS_SHOW && data.kind !== 'test') return;
    if (self.navigator.setAppBadge && data.kind !== 'test') {
      self.navigator.setAppBadge().catch(() => {});
    }
    await self.registration.showNotification(data.title || 'Ghost-mux', {
      body: data.body || '',
      tag: data.tag || 'ghost-mux',
      renotify: true,
      icon: '/icon-192.png',
      badge: '/icon-192.png',
      timestamp: data.ts || Date.now(),
      data: { url: data.url || '/', ptyId: data.pty_id || null, chatId: data.chat_id || null },
    });
  })());
});

self.addEventListener('notificationclick', (event) => {
  event.notification.close();
  const { url = '/', ptyId = null, chatId = null } = event.notification.data || {};
  event.waitUntil((async () => {
    const windows = await self.clients.matchAll({ type: 'window', includeUncontrolled: true });
    const client = windows.find((c) => new URL(c.url).origin === self.location.origin);
    if (client) {
      client.postMessage(chatId ? { type: 'open-chat', chatId } : { type: 'open-pty', ptyId });
      return client.focus();
    }
    return self.clients.openWindow(url);
  })());
});

// The browser rotated the subscription: hand the new one to the server.
self.addEventListener('pushsubscriptionchange', (event) => {
  const options = event.oldSubscription && event.oldSubscription.options;
  if (!options) return;
  event.waitUntil(
    self.registration.pushManager.subscribe(options).then((subscription) =>
      fetch('/push/subscribe', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ subscription: subscription.toJSON() }),
      })
    ).catch(() => {})
  );
});
