// Keeps the page itself on the phone, so that it opens and says what is wrong
// when the Mac cannot be reached, and takes notifications while it is closed.
// Of the runs it keeps nothing.

declare const self: ServiceWorkerGlobalScope;

/** What the page is made of, as `page.rs` serves it. */
const FILES = ["/", "/app.css", "/app.js", "/paint.js", "/app.webmanifest", "/favicon.ico", "/icon.png"];

/** How long a Mac that may be asleep gets to answer. */
const PATIENCE = 4000;
/** For how long it then counts as away, so that not each file waits for it. */
const AWAY = 10_000;
let awayAt = Number.NEGATIVE_INFINITY;

self.addEventListener("install", (event) => {
  const keep = caches.open("page").then((kept) => kept.addAll(FILES));
  event.waitUntil(keep.then(() => self.skipWaiting()));
});

self.addEventListener("activate", (event) => {
  event.waitUntil(Promise.all([self.clients.claim(), forget()]));
});

/** Drop what an older page was made of. */
async function forget() {
  const kept = await caches.open("page");
  const old = (await kept.keys()).filter(({ url }) => !FILES.includes(new URL(url).pathname));
  await Promise.all(old.map((file) => kept.delete(file)));
}

self.addEventListener("fetch", (event) => {
  const { pathname, origin } = new URL(event.request.url);
  if (event.request.method === "GET" && origin === location.origin && FILES.includes(pathname)) {
    event.respondWith(newest(pathname));
  }
});

async function newest(pathname: string) {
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

// Notifications.

/** What `push.rs` sends. */
type News = {
  title: string;
  body: string;
  /** The run it is about, by its id. */
  tag?: string;
  /** All that have something new. */
  data?: { news?: string[] };
  app_badge?: string;
};

// A newer Safari made one already, and shows that and the count on the icon by
// itself, once this is through.
self.addEventListener("push", (event) => {
  const { notification } = event as PushEvent & { notification?: News };
  if (notification) return event.waitUntil(clear(notification));
  const sent = event.data?.json() as { notification: News } | undefined;
  if (sent) event.waitUntil(show(sent.notification));
});

/** Take away what was said before about the run `tag`, which Safari does not do
    by itself, and about those that have no `news` any more. */
async function clear({ tag, data }: News) {
  const isOver = (run: string) => run === tag || (data?.news && !data.news.includes(run));
  for (const one of await self.registration.getNotifications()) if (isOver(one.tag)) one.close();
}

async function show(news: News) {
  const { title, body, tag, app_badge: count } = news;
  await clear(news);
  if (count) await navigator.setAppBadge?.(Number(count)).catch(() => {});
  // Not every browser knows of the last, which its types leave out.
  const how: NotificationOptions & { renotify: boolean } = { body, tag, icon: "/icon.png", renotify: !!tag };
  await self.registration.showNotification(title, how);
}

self.addEventListener("notificationclick", (event) => {
  event.notification.close();
  event.waitUntil(visit(event.notification.tag));
});

async function visit(run: string) {
  const [page] = await self.clients.matchAll({ type: "window", includeUncontrolled: true });
  if (!page) return self.clients.openWindow(`/#/${run}`);
  page.postMessage({ open: run });
  return page.focus();
}
