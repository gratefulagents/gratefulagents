// This device: letting it in, what it hears while this is closed, and what the
// user can set here.

import { isWriting } from "./compose.js";
import { $, button, clock, daysAgo, device, el, face, icon, isNews } from "./dom.js";
import { runs } from "./home.js";
import { get, now, tell } from "./net.js";
import { isInView, lastTouch, want, wants } from "./news.js";
import { go, open } from "./route.js";
import { choice, form, sheet, toggle } from "./sheet.js";

const OFFER = "Hear when a run is done, fails or needs your answer, also while this is closed.";

// Before there is anything to show.

export function door(title, { mood = "works", text = "", problem = "", connect = false, retry = false } = {}) {
  $("app").hidden = $("reach").hidden = true;
  $("door").hidden = false;
  $("door-face").replaceChildren(face(mood));
  $("door-title").textContent = title;
  $("door-text").textContent = text;
  $("door-text").hidden = !text;
  $("door-problem").textContent = problem;
  $("door-problem").hidden = !problem;
  $("door-steps").hidden = $("connect").hidden = !connect;
  $("retry").hidden = !retry;
}

/** The code in a link to connect with, or in what was pasted for one. */
export const codeIn = (link) => link.trim().match(/(?:^|#pair=)([0-9a-f]{64})$/)?.[1];

// Notifications. An iPhone or iPad has them once this is on its Home Screen.

/** What takes them, also while this is closed. */
let worker;
/** What it takes: only what it shows, and only from the Mac with this key. */
let terms;
/** Whether they are on, whether that is known, and what is in the way. */
export const bell = { known: false, on: false, busy: false, why: "" };

/** Where the Mac can notify this device, which is the same each time. */
async function subscribe() {
  const { pushManager } = worker;
  try {
    return await pushManager.subscribe(terms);
  } catch (error) {
    // There is one for another key, as from before the Mac was set up anew.
    if (error.name !== "InvalidStateError") throw error;
    await (await pushManager.getSubscription())?.unsubscribe();
    return pushManager.subscribe(terms);
  }
}

/** Tell the Mac where to send them, and which. At `first` it sends one right
    away. */
const notifyAt = (to, first = false) =>
  tell("/remote/push", { to: { ...to.toJSON(), page: location.origin, wants }, first }, 30_000);

/** Find out whether they are on here. The Mac is told so again, as it may have
    forgotten. */
export async function checkBell() {
  if (!worker?.pushManager) return;
  const isFirst = !bell.known;
  try {
    const { key } = await get("/remote/push");
    terms = { userVisibleOnly: true, applicationServerKey: key };
    const may = await worker.pushManager.permissionState(terms);
    const on = may === "granted" && !!(await worker.pushManager.getSubscription());
    showBell({ known: true, on, why: may === "denied" ? blocked() : "" });
    if (isOffered()) offer();
    if (on) await notifyAt(await subscribe());
    if (!on || !isFirst) return;
    // What is gone already was not tapped just now.
    await past();
    tidy();
  } catch {
    // The list says when the Mac cannot be reached.
  }
}

function showBell(now) {
  Object.assign(bell, now);
  dispatchEvent(new Event("bell"));
}

async function turnOn() {
  let to;
  try {
    // The phone asks the user, if they never said.
    to = await subscribe();
    await notifyAt(to, true);
    showBell({ on: true });
  } catch (error) {
    await to?.unsubscribe();
    const may = await worker.pushManager.permissionState(terms);
    const why = { denied: blocked(), granted: `They could not be turned on. ${error.message}` }[may];
    showBell({ on: false, why: why ?? "" });
  }
}

const blocked = () =>
  navigator.standalone
    ? `This ${device()} does not allow notifications from here. To change that, open its Settings, then Notifications, then ${$("icon-name").content}.`
    : "This browser does not allow notifications from here. To change that, open its settings for this page.";

async function turnOff() {
  const to = await worker.pushManager.getSubscription();
  await to?.unsubscribe();
  showBell({ on: false });
  // If this does not get there, it finds out as it sends the next one.
  await tell("/remote/push", { to: null }).catch(() => {});
}

export async function turn(on) {
  localStorage.setItem("offered", "yes");
  hint();
  showBell({ busy: true, why: "" });
  try {
    await (on ? turnOn() : turnOff());
  } finally {
    showBell({ busy: false });
  }
}

/** Whether they could be on, and the user has said nothing to that yet. */
export const isOffered = () => bell.known && !bell.on && !bell.busy && !bell.why && !localStorage.getItem("offered");

// What is said once above the list.

function hint(sign, words, ...buttons) {
  $("hint").hidden = !words;
  if (words) $("hint").replaceChildren(icon(sign), el("p", {}, words), el("div", {}, ...buttons));
}

function offer() {
  const no = () => {
    localStorage.setItem("offered", "yes");
    showBell({});
    hint();
  };
  const yes = async () => {
    await turn(true);
    if (bell.why) hint("bell", bell.why, button("quietly", () => hint(), "OK"));
  };
  hint("bell", OFFER, button("quietly", no, "Not now"), button("main", yes, "Turn on"));
}

const canNotify = () => "PushManager" in window && !!navigator.serviceWorker;
/** Only iOS says whether this was opened from the Home Screen. */
const canInstall = () => navigator.standalone === false;
const howToInstall = () => [
  "To open this like an app and get notifications, tap Share in Safari, then ",
  el("b", {}, "Add to Home Screen"),
  ". You stay connected there.",
];

if (canInstall() && !localStorage.getItem("installed")) {
  const done = () => {
    localStorage.setItem("installed", "yes");
    hint();
  };
  hint("share", el("span", {}, howToInstall()), button("quietly", done, "Got it"));
}

// Settings.

/** `gone` hears that this device is let in no more. */
export function showSettings(place, gone) {
  const usage = el("section", { className: "group" });
  const bells = choice({ sign: "bell", name: "Notifications", about: heard(), act: showBells });
  const drawBells = () => (bells.querySelector("small").textContent = heard());
  const none = canInstall() ? howToInstall() : "This browser shows no notifications from here.";

  async function drawUsage() {
    const title = el("h3", {}, "Subscriptions");
    const reads = el("p", { className: "note" }, icon("turning"), el("span", {}, "Reading how much is used"));
    usage.replaceChildren(title, reads);
    let parts;
    try {
      const { plans } = await get("/remote/usage", 30_000);
      const none = el("p", { className: "quiet" }, "Your Mac is signed in to none.");
      parts = plans.length ? plans.map(planOf) : [none];
    } catch (error) {
      parts = [el("p", { className: "problem" }, error.message)];
    }
    usage.replaceChildren(title, ...parts);
  }

  const askLeave = () => {
    node.close();
    const act = async () => {
      await tell("/remote/leave");
      gone();
    };
    const about = "It then sees none of your runs. To connect it again, scan a new code in the settings on your Mac.";
    const asks = form(`Disconnect this ${device()}?`, "Disconnect", act, el("p", { className: "quiet" }, about));
    asks.classList.add("danger");
  };
  const about = `It is connected to ${place}`;
  const node = sheet(
    "Settings",
    canNotify() ? bells : el("p", { className: "quiet" }, none),
    usage,
    el(
      "section",
      { className: "group" },
      el("h3", {}, `This ${device()}`),
      choice({ sign: "close", name: "Disconnect", about, danger: true, act: askLeave }),
    ),
  );
  drawUsage();
  addEventListener("bell", drawBells);
  node.addEventListener("close", () => removeEventListener("bell", drawBells));
}

/** What the user hears of their runs here. */
function heard() {
  if (!bell.on) return bell.why ? "Something is in the way" : "Off";
  const when = [wants.asks && "needs your answer", wants.done && "is done", wants.failed && "fails"].filter(Boolean);
  if (!when.length) return "On, but for nothing";
  const last = when.pop();
  return `When a run ${when.length ? `${when.join(", ")} or ${last}` : last}`;
}

/** What each kind says, with what the run says to it and without. */
const SAMPLES = {
  done: ["Fix the login form", "Done.", "It kept an old session, and now asks anew once that is over."],
  asks: ["Ship the new release", "Needs your answer.", "Wants to run make deploy"],
  failed: ["Update the packages", "Failed.", "No internet connection. Send a message to go on."],
};

/** Notifications: whether there are any, about what, and what they say. */
function showBells() {
  let shown = Object.keys(SAMPLES).find((kind) => wants[kind]) ?? "done";
  let saying;
  let wrong = "";

  /** Keep what was chosen. The Mac is told once the user is through. */
  function choose(change) {
    want(change);
    shown = Object.keys(SAMPLES).find((kind) => change[kind]) ?? shown;
    showBell({});
    clearTimeout(saying);
    saying = setTimeout(async () => {
      const to = await worker.pushManager.getSubscription();
      // If this does not get there, it is said as the Mac is reached again.
      if (to) notifyAt(to).catch(() => {});
    }, 400);
  }

  const title = el("b", {});
  const words = el("p", {});
  const sample = el("div", { className: "sample" }, el("img", { src: "/icon.png", alt: "" }), title, el("time", {}, "now"), words);
  const main = toggle({ name: "Notifications", about: "Also while this is closed", act: turn });
  const kind = (name, words) => toggle({ name: words, on: wants[name], act: (on) => choose({ [name]: on }) });
  const kinds = el(
    "section",
    { className: "group" },
    el("h3", {}, "When a run"),
    kind("asks", "Needs your answer"),
    kind("done", "Is done"),
    kind("failed", "Fails or stops by itself"),
  );
  const says = toggle({
    name: "Show what it says",
    about: "Its answer, what it wants to do or why it failed",
    on: wants.says,
    act: (on) => choose({ says: on }),
  });
  const note = `Only this ${device()} can open what your Mac sends. It may show it while it is locked.`;
  const why = el("p", { className: "problem", role: "alert" });
  const once = button("chip", sendOne, icon("bell"), "Send me one now");
  const sent = el("p", { className: "quiet", role: "status" });
  const rest = el("div", { className: "bells" }, kinds, says, el("p", { className: "quiet" }, note), once, sent);

  async function sendOne() {
    once.disabled = true;
    wrong = sent.textContent = "";
    try {
      await notifyAt(await subscribe(), true);
      sent.textContent = `On its way. If nothing shows up, check that no Focus is on, and look at Notifications in this ${device()}’s Settings.`;
    } catch (error) {
      wrong = error.message;
    }
    draw();
    once.disabled = false;
  }

  function draw() {
    const [name, what, more] = SAMPLES[shown];
    title.textContent = name;
    words.textContent = wants.says ? `${what} ${more}` : what;
    // It stays as the user made it until it is so.
    if (!bell.busy) main.input.checked = bell.on;
    main.input.disabled = bell.busy || !bell.known;
    rest.hidden = !bell.on;
    why.textContent = bell.why || wrong;
    why.hidden = !why.textContent;
    sent.hidden = !sent.textContent;
  }
  draw();
  const node = sheet("Notifications", sample, main, why, rest);
  addEventListener("bell", draw);
  node.addEventListener("close", () => removeEventListener("bell", draw));
}

/** How much is used of a subscription. */
function planOf({ name, windows, reached, credits, problem }) {
  const window = ({ name, used, resets_at }) => {
    const full = el("i", {});
    full.style.width = `${used}%`;
    const bar = el("div", { className: used >= 90 ? "meter near" : "meter", role: "meter" }, full);
    const now = `${Math.round(used)}`;
    Object.assign(bar, { ariaValueMin: "0", ariaValueMax: "100", ariaValueNow: now, ariaLabel: name });
    return el(
      "div",
      { className: "window" },
      el("p", {}, el("span", {}, name), el("b", {}, `${now}% used`)),
      bar,
      resets_at && el("small", {}, `Starts over ${comes(resets_at)}`),
    );
  };
  return el(
    "div",
    { className: "plan" },
    el("h4", {}, name),
    ...windows.map(window),
    reached && el("p", { className: "problem" }, reached),
    credits && el("p", { className: "quiet" }, credits),
    problem && el("p", { className: "problem" }, problem),
    !windows.length && !reached && !credits && !problem && el("p", { className: "quiet" }, "Usage limits aren’t available here."),
  );
}

/** When something is that is still to come. */
function comes(then) {
  const time = clock(then, then);
  const days = -daysAgo(then, now());
  if (days < 1) return `at ${time}`;
  if (days < 2) return `tomorrow at ${time}`;
  const far = days < 7 ? { weekday: "long" } : { month: "short", day: "numeric" };
  return `on ${new Date(then).toLocaleDateString("en", far)} at ${time}`;
}

// Getting from a notification to what it is about.

/** Open the run that one was about. */
function visit(id) {
  if (id && id !== open().run) go(`#/${id}`, !!open().run);
}

/** The runs with something new as that was last looked at, and what looks once
    more. */
let fresh;
let later;

/** Take away what was said of runs that have nothing new any more, or that the
    user has before them. With no `need`, only if which ones those are changed. */
export async function tidy(need = true) {
  const now = [...runs.values()].filter(isNews).map(({ id }) => id);
  const same = now.sort().join() === fresh;
  // Until they are listed nobody knows.
  if (!bell.on || $("app").hidden || (same && !need)) return;
  fresh = now.join();
  const all = await worker.getNotifications();
  const old = all.filter(({ tag }) => tag && (!now.includes(tag) || isInView(tag)));
  for (const one of old) one.close();
  clearTimeout(later);
  // An iPhone keeps one for half a minute, whatever it is told.
  if (old.length) later = setTimeout(tidy, 31_000);
}

/** Which are gone since that was asked last, and whether there may be more. */
async function past() {
  const there = await worker.getNotifications();
  return tell("/remote/push/gone", { runs: there.map(({ tag }) => tag) });
}

/** iOS opens the run itself if this was closed when one was tapped. Otherwise
    it only brings this back, and says nothing of it: then it is the one that is
    gone, if there is only one. One that was swiped away looks the same. */
async function back(since = lastTouch(), tries = 3) {
  // Nor is it one if they went on by themselves meanwhile, or left.
  const isFree = () => document.visibilityState === "visible" && lastTouch() === since && !isWriting();
  if (!navigator.standalone || !bell.on || !isFree()) return;
  // The Mac may be out of reach for a moment after the phone was locked.
  const { runs: gone, more } = await past().catch(() => ({ runs: [], more: true }));
  if (!isFree()) return;
  if (gone.length === 1) visit(gone[0]);
  else if (!gone.length && more && tries > 1) setTimeout(back, 1500, since, tries - 1);
}

document.addEventListener("visibilitychange", () => back());
navigator.serviceWorker?.addEventListener("message", ({ data }) => visit(data.open));
navigator.serviceWorker?.ready.then((ready) => {
  worker = ready;
  checkBell();
});
navigator.serviceWorker?.register("/worker.js").catch(() => {});
