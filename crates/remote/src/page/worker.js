// Keeps the page itself on the phone, so that it opens and says what is wrong
// when the Mac cannot be reached, and takes notifications while it is closed.
// Of the runs it keeps nothing.

const FILES = [
  "/",
  "/app.css",
  "/app.js",
  "/begin.js",
  "/changes.js",
  "/code.js",
  "/compose.js",
  "/dom.js",
  "/home.js",
  "/models.js",
  "/net.js",
  "/news.js",
  "/phone.js",
  "/route.js",
  "/run.js",
  "/sheet.js",
  "/app.webmanifest",
  "/favicon.ico",
  "/icon.png",
];

// How long a Mac that may be asleep gets to answer.
const PATIENCE = 4000;
// For how long it then counts as away, so that not each file waits for it.
const AWAY = 10_000;
let awayAt = -Infinity;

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
  const old = async () => (await kept.match(pathname)) ?? Response.error();
  if (Date.now() - awayAt < AWAY) return old();
  try {
    const response = await fetch(pathname, { signal: AbortSignal.timeout(PATIENCE) });
    if (response.ok) {
      await kept.put(pathname, response.clone());
      return response;
    }
  } catch {
    // It is out of reach.
  }
  awayAt = Date.now();
  return old();
}

// Each is about the run that is its `tag`. A newer Safari made one already, and
// shows that and the count on the icon by itself, once this is through.
addEventListener("push", (event) => {
  event.waitUntil(event.notification ? clear(event.notification) : show(event.data.json().notification));
});

/** Take away what was said before about the run `tag`, which Safari does not do
    by itself, and about those that have no `news` any more. */
async function clear({ tag, data }) {
  const isOver = (run) => run === tag || (data?.news && !data.news.includes(run));
  for (const one of await registration.getNotifications()) if (isOver(one.tag)) one.close();
}

async function show({ title, body, tag, data, app_badge: count }) {
  await clear({ tag, data });
  if (count) await navigator.setAppBadge?.(Number(count)).catch(() => {});
  await registration.showNotification(title, { body, tag, icon: "/icon.png", renotify: !!tag });
}

addEventListener("notificationclick", (event) => {
  event.notification.close();
  event.waitUntil(visit(event.notification.tag));
});

async function visit(run) {
  const [page] = await clients.matchAll({ type: "window", includeUncontrolled: true });
  if (!page) return clients.openWindow(`/#/${run}`);
  page.postMessage({ open: run });
  return page.focus();
}
