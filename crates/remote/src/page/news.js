// What the user hears while this is open: a banner for what became of a run
// they do not have before them. The Mac is told what they saw here, and then
// notifies no phone of it.

import { $, button, el, face, isNews, mood } from "./dom.js";
import { runs } from "./home.js";
import { tell } from "./net.js";
import { go, open } from "./route.js";

/** For how long after they touched the page the user is taken to be there, and
    how soon they are once they come back to it. */
const THERE = 5_000;
const COMES = 1_500;
/** How long a banner stays once they are there, and how soon after it came it
    can be tapped, so that a tap meant for what is beneath it gets there. */
const STAYS = 7_000;
const LOOK = 500;
/** How many there are at most. */
const MOST = 3;
/** How far one is pushed before that counts, and before it goes. */
const MOVES = 6;
const FAR = 24;

// Whether the user is there.

let touchedAt = 0;
let thereAt = Date.now();
/** What is done as soon as they are. */
const waits = new Set();

/** When they last touched the page. */
export const lastTouch = () => touchedAt;

const isVisible = () => document.visibilityState === "visible";
const isThere = () => isVisible() && Date.now() - thereAt < THERE;

function there() {
  thereAt = Date.now();
  for (const act of waits) {
    waits.delete(act);
    act();
  }
}

for (const type of ["pointerdown", "pointermove", "touchmove", "wheel", "keydown"]) {
  const touched = () => {
    touchedAt = Date.now();
    there();
  };
  addEventListener(type, touched, { capture: true, passive: true });
}

/** A notification that brought them back may lead on to another run. */
let coming;
document.addEventListener("visibilitychange", () => {
  thereAt = 0;
  clearTimeout(coming);
  if (isVisible()) coming = setTimeout(there, COMES);
});

/** Do `act` once the user is there. Returns what calls that off. */
export function whenThere(act) {
  if (isThere()) act();
  else waits.add(act);
  return () => waits.delete(act);
}

/** Whether the conversation of the run `id` is what they have before them. */
export const isInView = (id) => open().run === id && !$("run").inert;

/** Whether they see the run `id` in the list. */
function isListed(id) {
  const row = $("list").querySelector(`[href="#/${id}"]`);
  if (!row) return false;
  const { left, top, width, height } = row.getBoundingClientRect();
  return row.contains(document.elementFromPoint(left + width / 2, top + height / 2));
}

/** What of runs they want to hear on this device: `Wants` in `push.rs`. */
const ALL = { asks: true, done: true, failed: true, says: true };
export const wants = { ...ALL, ...JSON.parse(localStorage.getItem("wants")) };

export function want(change) {
  Object.assign(wants, change);
  localStorage.setItem("wants", JSON.stringify(wants));
}

// Telling it.

/** What takes each banner away, by the run it is about. */
const banners = new Map();
/** What is said once nothing lies over the page any more, by its run. */
const covered = new Map();
const isCovered = () => !!document.querySelector("dialog[open]");

/** Take in what became of some runs just now, each with a `text` to say it. */
export function takeNews(news) {
  for (const [id, close] of banners) if (!isNews(runs.get(id))) close();
  if (!isVisible()) return;
  for (const { run, text } of news) {
    const kind = { asks: "asks", done: "done", out: "failed" }[mood(runs.get(run))];
    if (wants[kind]) hear(run, text);
  }
}

function hear(id, text) {
  // The Mac waits a while for the user to have seen it, if it is shown at all.
  const say = (seen) => tell(`/remote/runs/${id}/shown`, { seen }).catch(() => {});
  if (isCovered()) {
    covered.set(id, text);
    return void say(false);
  }
  if (!isThere()) say(false);
  // Then `run.js` says that they did.
  if (isInView(id)) return;
  if (isListed(id)) whenThere(() => say(true));
  else show(id, text, () => say(true));
}

document.addEventListener(
  "close",
  () => {
    if (isCovered()) return;
    const all = [...covered];
    covered.clear();
    for (const [id, text] of all) if (isNews(runs.get(id))) hear(id, text);
  },
  true,
);

/** Show a banner about the run `id`, which does `see` once the user is there. */
function show(id, text, see) {
  banners.get(id)?.();
  const run = runs.get(id);
  const how = mood(run);
  const visit = () => {
    close();
    go(`#/${id}`, !!open().run);
  };
  const node = button(`banner fresh ${how}`, visit, face(how, id), el("b", {}, run.title), el("span", {}, text));
  let stays;
  setTimeout(() => node.classList.remove("fresh"), LOOK);
  pushes(node, close);
  $("banners").prepend(node);
  banners.set(id, close);
  if (banners.size > MOST) banners.values().next().value();
  const callOff = whenThere(() => {
    see();
    stays = setTimeout(close, STAYS);
  });

  async function close() {
    if (banners.get(id) === close) banners.delete(id);
    callOff();
    clearTimeout(stays);
    node.style.setProperty("--high", `${node.offsetHeight}px`);
    node.classList.add("gone");
    await Promise.allSettled(node.getAnimations().map(({ finished }) => finished));
    node.remove();
  }
}

/** Let `node` be pushed up to `close` it. */
function pushes(node, close) {
  let from = 0;
  let by = 0;
  node.addEventListener("touchstart", ({ touches }) => ([from, by] = [touches[0].clientY, 0]), { passive: true });
  node.addEventListener(
    "touchmove",
    (event) => {
      const now = event.touches[0].clientY - from;
      // A finger is never quite still as it taps.
      if (!by && Math.abs(now) < MOVES) return;
      by = now;
      node.classList.add("pulled");
      node.style.translate = `0 ${by < 0 ? by : by / 8}px`;
      event.preventDefault();
    },
    { passive: false },
  );
  const letGo = () => {
    node.classList.remove("pulled");
    node.style.translate = "";
    if (by < -FAR) close();
  };
  node.addEventListener("touchend", letGo);
  node.addEventListener("touchcancel", letGo);
}
