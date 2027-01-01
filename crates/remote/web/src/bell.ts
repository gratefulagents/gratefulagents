// Notifications: what this device hears while the page is closed. An iPhone or
// iPad has them once the page is on its Home Screen.

import { wants } from "./banners.tsx";
import { device, standalone } from "./device.ts";
import { isNews } from "./list.ts";
import { get, tell, told } from "./net.ts";
import { go, place } from "./route.ts";
import { owner, runs } from "./runs.ts";
import { store } from "./store.ts";
import { isInView, isVisible, lastTouch } from "./there.ts";
import { isWriting } from "./writing.ts";

/** What takes them, also while this is closed. */
let worker: ServiceWorkerRegistration | null = null;
/** What it takes: only what it shows, and only from the Mac with this key. */
let terms: PushSubscriptionOptionsInit;

type Bell = {
  /** Whether they are on, and whether that is known. */
  known: boolean;
  on: boolean;
  busy: boolean;
  /** What is in the way. */
  why: string;
  /** Whether the user was asked if they want them. */
  offered: boolean;
};
export const bell = store<Bell>({
  known: false,
  on: false,
  busy: false,
  why: "",
  offered: !!localStorage.getItem("offered"),
});
const know = (what: Partial<Bell>) => bell.set({ ...bell.get(), ...what });

export const canNotify = () => "PushManager" in window && !!navigator.serviceWorker;

/** Whether they could be on, and the user has said nothing to that yet. */
export const isOffered = ({ known, on, busy, why, offered }: Bell) => known && !on && !busy && !why && !offered;

/** The user said what they want of them. */
export function decline() {
  localStorage.setItem("offered", "yes");
  know({ offered: true });
}

/** Where the Mac can notify this device, which is the same each time. */
async function subscribe({ pushManager }: ServiceWorkerRegistration) {
  try {
    return await pushManager.subscribe(terms);
  } catch (error) {
    // There is one for another key, as from before the Mac was set up anew.
    if (!(error instanceof DOMException) || error.name !== "InvalidStateError") throw error;
    await (await pushManager.getSubscription())?.unsubscribe();
    return pushManager.subscribe(terms);
  }
}

/** Tell the Mac where to send them, and which. At `first` it sends one right
    away. */
const notifyAt = (to: PushSubscription, first = false) =>
  tell("/remote/push", { to: { ...to.toJSON(), page: location.origin, wants: wants.get() }, first }, 30_000);

/** Find out whether they are on here. The Mac is told so again, as it may have
    forgotten. */
export async function checkBell() {
  if (!worker?.pushManager) return;
  const isFirst = !bell.get().known;
  try {
    const { key } = await get<{ key: string }>("/remote/push");
    terms = { userVisibleOnly: true, applicationServerKey: key };
    const may = await worker.pushManager.permissionState(terms);
    const on = may === "granted" && !!(await worker.pushManager.getSubscription());
    know({ known: true, on, why: may === "denied" ? blocked() : "" });
    if (on) await notifyAt(await subscribe(worker));
    if (!on || !isFirst) return;
    // What is gone already was not tapped just now.
    await past(worker);
    void tidy();
  } catch {
    // The list says when the Mac cannot be reached.
  }
}

function blocked() {
  const name = owner.get().user || "gratefulagents";
  return standalone()
    ? `This ${device()} does not allow notifications from here. To change that, open its Settings, then Notifications, then ${name}.`
    : "This browser does not allow notifications from here. To change that, open its settings for this page.";
}

async function turnOn(worker: ServiceWorkerRegistration) {
  let to: PushSubscription | null = null;
  try {
    // The phone asks the user, if they never said.
    to = await subscribe(worker);
    await notifyAt(to, true);
    know({ on: true });
  } catch (error) {
    await to?.unsubscribe();
    const may = await worker.pushManager.permissionState(terms);
    const why = may === "denied" ? blocked() : may === "granted" ? `They could not be turned on. ${told(error)}` : "";
    know({ on: false, why });
  }
}

async function turnOff(worker: ServiceWorkerRegistration) {
  await (await worker.pushManager.getSubscription())?.unsubscribe();
  know({ on: false });
  // If this does not get there, it finds out as it sends the next one.
  await tell("/remote/push", { to: null }).catch(() => {});
}

export async function turn(on: boolean) {
  if (!worker) return;
  decline();
  know({ busy: true, why: "" });
  try {
    await (on ? turnOn(worker) : turnOff(worker));
  } finally {
    know({ busy: false });
  }
}

/** Have the Mac send one now. */
export async function sendOne() {
  if (worker) await notifyAt(await subscribe(worker), true);
}

// The Mac is told what they are to say once the user is through.
let saying: ReturnType<typeof setTimeout> | undefined;
wants.follow(() => {
  clearTimeout(saying);
  saying = setTimeout(async () => {
    const to = await worker?.pushManager.getSubscription();
    // If this does not get there, it is said as the Mac is reached again.
    if (to) notifyAt(to).catch(() => {});
  }, 400);
});

// Getting from a notification to what it is about.

/** Open the run that one was about. */
function visit(id?: string) {
  if (id && id !== place.get().run) go(`#/${id}`, !!place.get().run);
}

/** The runs with something new as that was last looked at, and what looks once
    more. */
let fresh: string | undefined;
let later: ReturnType<typeof setTimeout> | undefined;

/** Take away what was said of runs that have nothing new any more, or that the
    user has before them. With no `need`, only if which ones those are changed. */
export async function tidy(need = true) {
  const now = [...runs.get().values()].filter(isNews).map(({ id }) => id);
  const is = now.sort().join();
  // Until they are listed nobody knows.
  if (!worker || !bell.get().on || !owner.get().place || (is === fresh && !need)) return;
  fresh = is;
  const all = await worker.getNotifications();
  const old = all.filter(({ tag }) => tag && (!now.includes(tag) || isInView(tag)));
  for (const one of old) one.close();
  clearTimeout(later);
  // An iPhone keeps one for half a minute, whatever it is told.
  if (old.length) later = setTimeout(tidy, 31_000);
}

/** Which are gone since that was asked last, and whether there may be more. */
async function past(worker: ServiceWorkerRegistration) {
  const there = await worker.getNotifications();
  return tell<{ runs: string[]; more: boolean }>("/remote/push/gone", { runs: there.map(({ tag }) => tag) });
}

/** iOS opens the run itself if this was closed when one was tapped. Otherwise
    it only brings this back, and says nothing of it: then it is the one that is
    gone, if there is only one. One that was swiped away looks the same. */
async function back(since = lastTouch(), tries = 3) {
  // Nor is it one if they went on by themselves meanwhile, or left.
  const isFree = () => isVisible() && lastTouch() === since && !isWriting();
  if (!worker || !standalone() || !bell.get().on || !isFree()) return;
  // The Mac may be out of reach for a moment after the phone was locked.
  const { runs: gone, more } = await past(worker).catch(() => ({ runs: [] as string[], more: true }));
  if (!isFree()) return;
  if (gone.length === 1) visit(gone[0]);
  else if (!gone.length && more && tries > 1) setTimeout(back, 1500, since, tries - 1);
}

/** Have what takes them do so from now on. */
export function wake() {
  // `vite dev` has none.
  if (!navigator.serviceWorker || import.meta.env.DEV) return;
  document.addEventListener("visibilitychange", () => void back());
  navigator.serviceWorker.addEventListener("message", ({ data }) => visit((data as { open?: string }).open));
  navigator.serviceWorker.register("/worker.js").catch(() => {});
  void navigator.serviceWorker.ready.then((ready) => {
    worker = ready;
    void checkBell();
  });
}
