// Keeps the page itself on the phone, so that it opens and says what is wrong
// when the Mac cannot be reached. It never keeps anything of a run.

const FILES = ["/", "/app.css", "/app.js", "/app.webmanifest", "/icon.png"];

// How long a Mac that may be asleep gets to answer.
const PATIENCE = 4000;

addEventListener("install", (event) => {
  const keep = caches.open("page").then((kept) => kept.addAll(FILES));
  event.waitUntil(keep.then(() => skipWaiting()));
});

addEventListener("activate", (event) => event.waitUntil(clients.claim()));

addEventListener("fetch", (event) => {
  const { pathname, origin } = new URL(event.request.url);
  if (event.request.method === "GET" && origin === location.origin && FILES.includes(pathname)) {
    event.respondWith(newest(pathname));
  }
});

async function newest(pathname) {
  const kept = await caches.open("page");
  try {
    const response = await fetch(pathname, { signal: AbortSignal.timeout(PATIENCE) });
    if (response.ok) {
      await kept.put(pathname, response.clone());
      return response;
    }
  } catch {
    // It is out of reach.
  }
  return (await kept.match(pathname)) ?? Response.error();
}
