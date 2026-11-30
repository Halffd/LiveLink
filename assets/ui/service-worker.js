// LiveLink remote shell service worker.
//
// Scope is deliberately narrow: it caches the phone-first shell (HTML, script,
// manifest, icons) and leaves every LiveLink API read on the network. The
// remote's value is live state, so caching screen/channel responses would
// show a phone a TV that no longer exists.

const CACHE = 'livelink-remote-v1';

const SHELL = [
  '/',
  '/index.html',
  '/app.js',
  '/manifest.webmanifest',
  '/icon.svg',
  '/icon-192.png',
  '/icon-512.png',
];

self.addEventListener('install', (event) => {
  event.waitUntil(
    caches
      .open(CACHE)
      .then((cache) => cache.addAll(SHELL))
      .then(() => self.skipWaiting())
  );
});

self.addEventListener('activate', (event) => {
  event.waitUntil(
    caches
      .keys()
      .then((keys) =>
        Promise.all(keys.filter((key) => key !== CACHE).map((key) => caches.delete(key)))
      )
      .then(() => self.clients.claim())
  );
});

self.addEventListener('fetch', (event) => {
  const request = event.request;
  if (request.method !== 'GET') return;

  const url = new URL(request.url);
  if (url.origin !== self.location.origin) return;

  // Live state is never cached: every screen/queue/stream read goes to the
  // server so the phone shows what the TV is doing now, not what it did.
  if (
    url.pathname.startsWith('/status') ||
    url.pathname.startsWith('/screens') ||
    url.pathname.startsWith('/channels') ||
    url.pathname.startsWith('/streams') ||
    url.pathname.startsWith('/health') ||
    url.pathname.startsWith('/queues') ||
    url.pathname.startsWith('/tokenize')
  ) {
    return;
  }

  event.respondWith(
    (async () => {
      const cache = await caches.open(CACHE);
      if (request.mode === 'navigate') {
        try {
          const fresh = await fetch(request);
          cache.put('/', fresh.clone());
          return fresh;
        } catch (error) {
          const cached = await cache.match('/');
          if (cached) return cached;
          return new Response('LiveLink remote offline', {
            status: 503,
            headers: { 'Content-Type': 'text/plain; charset=utf-8' },
          });
        }
      }

      const cached = await cache.match(request);
      if (cached) return cached;

      const fresh = await fetch(request);
      if (fresh.ok) cache.put(request, fresh.clone());
      return fresh;
    })()
  );
});