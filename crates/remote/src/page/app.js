// Connecting, and which screen is shown.

import { begin, lookForNew } from "./begin.js";
import { isWriting, refresh } from "./compose.js";
import { $, build, device, face, hasKeys } from "./dom.js";
import { mark, showRuns, takeRuns } from "./home.js";
import { learn } from "./models.js";
import { follow, tell } from "./net.js";
import { takeNews } from "./news.js";
import { checkBell, codeIn, door, showSettings, tidy } from "./phone.js";
import { leave, onMove, open } from "./route.js";
import { converse } from "./run.js";
import { closeAll } from "./sheet.js";

/** What the list is followed by, and what is open: a run or a new one. */
let list;
let shown = null;
/** A code to connect with, until it is known whether this needs one. */
let code = given();

/** The code in the address, which is not left where it could be seen or kept. */
function given() {
  if (!location.hash.startsWith("#pair=")) return null;
  const code = codeIn(location.hash);
  history.replaceState(null, "", "#/");
  return code;
}

// Letting this device in, and following the list.

function start() {
  list?.stop();
  if ($("app").hidden) door("Connecting");
  list = follow(() => "/remote/runs", takeList, (trouble) => {
    if (trouble?.kind === "no") {
      const had = code;
      code = null;
      list.stop();
      return void (had ? connect(had) : locked());
    }
    if (trouble && $("app").hidden) {
      return door("Not connected", { mood: "out", text: trouble.message, retry: true });
    }
    $("reach").lastElementChild.textContent = trouble?.message ?? "";
    $("reach").hidden = !trouble;
    document.body.classList.toggle("lost", !!trouble);
    if (trouble) return;
    // They may have changed meanwhile, or never came.
    if (shown?.id === "new") shown.check();
    else learn("models").then(refresh);
    checkBell();
  });
}

function takeList(now) {
  code = null;
  if (now.page && now.page !== build && renew(now.page)) return;
  takeRuns(now);
  if ($("app").hidden) {
    $("door").hidden = true;
    $("app").hidden = false;
    // Only now can the run be opened that the address names.
    show(false);
  }
  takeNews(now.news);
  tidy(!!now.page);
  lookForNew();
}

/** The app was updated: load its page, unless something is being written. */
function renew(page) {
  if (isWriting() || sessionStorage.getItem("renewed") === page) return false;
  sessionStorage.setItem("renewed", page);
  location.reload();
  return true;
}

function locked(problem) {
  list?.stop();
  shown?.stop();
  shown = null;
  // Nothing of the runs stays here, nor is counted or told any more.
  takeRuns({ place: "", runs: [], gone: [] });
  takeNews([]);
  tidy();
  closeAll();
  door(`Connect this ${device()}`, { mood: "greets", problem, connect: true });
}

async function connect(code) {
  door("Connecting");
  try {
    await tell("/remote/pair", { code, name: device() });
    start();
  } catch (error) {
    const used = "That link was used already, or is over 10 minutes old. Get a new one on your Mac.";
    locked(error.kind === "no" ? used : error.message);
  }
}

$("connect").addEventListener("submit", (event) => {
  event.preventDefault();
  const code = codeIn($("link").value);
  $("link").value = "";
  if (code) connect(code);
  else locked("That is not a link from Settings, Remote. Copy it there and paste it here.");
});
$("retry").addEventListener("click", start);
$("set").addEventListener("click", () => showSettings($("place").textContent, () => locked()));
// A link that is opened where this is open already loads nothing anew.
addEventListener("hashchange", () => {
  const code = given();
  if (code && $("app").hidden) connect(code);
});

// Which screen is shown.

/** Show what the address says. What the user `tapped` moves into view. */
function show(tapped) {
  if ($("app").hidden) return;
  const { run, changes } = open();
  const isNew = run === "new";
  const isOther = run !== (shown?.id ?? null);
  closeAll();
  if (isOther) {
    shown?.stop();
    shown = isNew ? begin() : run ? converse(run) : null;
  }
  const { classList } = document.body;
  classList.toggle("still", !tapped || isNew);
  classList.toggle("reading", !!run);
  classList.toggle("reviewing", changes);
  shown?.review(changes);
  place();
  mark();
  shown?.look?.();
  tidy();
  // For who has the page read out: this is another screen.
  if (isNew && isOther && (tapped || hasKeys())) $("text").focus({ preventScroll: true });
  else if (changes) $("changes-title").focus({ preventScroll: true });
  else if (run && isOther) $("title").focus({ preventScroll: true });
}

/** Leave out of reach what is not in view: on a phone, all but one screen. */
function place() {
  const { run, changes } = open();
  const isAlone = (id) => getComputedStyle($(id)).position === "absolute";
  $("home").inert = !!run && isAlone("home");
  $("run").inert = isAlone("run") && (!run || (changes && isAlone("changes")));
  $("changes").inert = !changes;
}
addEventListener("resize", place);

onMove(show);
$("leave").addEventListener("click", (event) => {
  event.preventDefault();
  leave("#/");
});
for (const node of document.querySelectorAll("[data-face]")) node.append(face(node.dataset.face));

// A phone lets go of its connections while it is locked.
function check() {
  if (document.visibilityState !== "visible") return;
  list?.check();
  shown?.check();
  if (!$("app").hidden) showRuns();
}
document.addEventListener("visibilitychange", check);
addEventListener("online", check);
addEventListener("pageshow", check);

// iOS lays its keyboard over the page and moves that up, rather than leave it
// less room.
const view = window.visualViewport;
function fit() {
  if (view.scale > 1.01) return;
  const under = Math.max(0, innerHeight - view.height);
  const { style } = document.documentElement;
  style.setProperty("--height", `${view.height}px`);
  style.setProperty("--under", `${under}px`);
  document.body.classList.toggle("typing", under > 120);
  scrollTo(0, 0);
}
view?.addEventListener("resize", fit);
view?.addEventListener("scroll", fit);

start();
