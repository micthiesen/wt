// Keeps the page's own files, so the app opens, shows what is unsent and takes
// a message while the laptop cannot be reached. Nothing from /api is kept.
const BUILD = '__BUILD__';
const CACHE = `wt-${BUILD}`;
const FILES = ['/', '/app.js', '/md.js', '/app.css', '/manifest.webmanifest', '/icon-180.png', '/icon-192.png'];

self.addEventListener('install', (event) => {
  event.waitUntil(
    caches
      .open(CACHE)
      .then((cache) =>
        Promise.all(
          FILES.map(async (file) => {
            // A reverse proxy may cache scripts and styles whatever wt says
            // (Nginx Proxy Manager's "Cache Assets"): without the build in the
            // address this cache could keep another build's files for good.
            const response = await fetch(`${file}?v=${BUILD}`, { cache: 'reload' });
            if (!response.ok) throw new Error(`${file}: ${response.status}`);
            await cache.put(file, response);
          }),
        ),
      )
      .then(() => self.skipWaiting()),
  );
});

self.addEventListener('activate', (event) => {
  event.waitUntil(
    caches
      .keys()
      .then((names) => Promise.all(names.filter((name) => name !== CACHE).map((name) => caches.delete(name))))
      .then(() => self.clients.claim()),
  );
});

self.addEventListener('fetch', (event) => {
  const url = new URL(event.request.url);
  if (event.request.method !== 'GET' || url.origin !== self.location.origin || !FILES.includes(url.pathname)) return;
  event.respondWith(
    caches.open(CACHE).then(async (cache) => (await cache.match(url.pathname)) ?? fetch(event.request)),
  );
});
