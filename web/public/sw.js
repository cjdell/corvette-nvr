// Online-only: never intercept or persist login, API, or media requests.
self.addEventListener('fetch', event => {
  if (event.request.mode === 'navigate' && new URL(event.request.url).pathname === '/') {
    event.respondWith(fetch(event.request).catch(() => new Response(
      'Corvette NVR is offline. Reconnect and reload to view your cameras.',
      { headers: { 'Content-Type': 'text/plain', 'Cache-Control': 'no-store' } }
    )));
  }
});
