// Keeps the page itself on the phone, so that it opens and says what is wrong
// when the Mac cannot be reached, and takes notifications while it is closed.
// Of a run it never keeps more than its id.

const FILES = ["/", "/app.css", "/app.js", "/app.webmanifest", "/favicon.ico", "/icon.png"];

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

// Each is about the run that is its `tag`.
addEventListener("push", (event) => {
  // A newer Safari made one already, and shows that by itself.
  const made = event.notification;
  if (made) return event.waitUntil(note(made.tag));
  const { title, body, tag } = event.data.json().notification;
  const options = { body, tag, icon: "/icon.png", renotify: !!tag };
  event.waitUntil(registration.showNotification(title, options));
});

/** Safari does not put it in the place of the last one about `run`. Nor does it
    say that one was tapped while the page is only out of sight, which `app.js`
    finds out by what is noted here. */
async function note(run) {
  if (!run) return;
  for (const last of await registration.getNotifications({ tag: run })) last.close();
  await (await caches.open("news")).put(`/${run}`, new Response());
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
