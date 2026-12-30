// The list of runs, those that need the user first.

import { $, ago, button, daysAgo, el, face, icon, isNews, isWide, mood, sentence } from "./dom.js";
import { now, tell } from "./net.js";
import { leads, open } from "./route.js";

const NEEDS = "Needs you";
const UNREAD = "Unread";
/** What the list is parted into, in that order. */
const PARTS = [NEEDS, "Working", UNREAD, "Today", "Yesterday", "Past week", "Older"];

/** The runs, by their ids. */
export const runs = new Map();
/** The row of each, with what it says. */
const rows = new Map();
const parts = new Map();
/** How many of them the app's icon says have something new. */
let badged = null;
/** What the user looks for, if they do: words, and the folder it is in. */
let finding = null;

function partOf(run, time) {
  if (run.asks) return NEEDS;
  if (run.status === "running") return "Working";
  if (run.unread) return UNREAD;
  const days = daysAgo(run.updated_at, time);
  if (days < 2) return days < 1 ? "Today" : "Yesterday";
  return days < 7 ? "Past week" : "Older";
}

/** Take in what changed about them, or with a `place` all of them, and whose
    they are if that is not plain by the place. */
export function takeRuns({ place, user, runs: changed, gone }) {
  if (place !== undefined) {
    runs.clear();
    $("place").textContent = $("small").textContent = user ? `${user} on ${place}` : place;
    // Each user of a Mac has an icon on the phone, by this name.
    $("icon-name").content = user || "gratefulagents";
  }
  for (const run of changed) runs.set(run.id, run);
  for (const id of gone) runs.delete(id);
  showRuns();
  badge([...runs.values()].filter(isNews).length);
}

export function showRuns() {
  const time = now();
  const newest = (one, other) => other.updated_at - one.updated_at || (one.id < other.id ? 1 : -1);
  const all = [...runs.values()].sort(newest);
  const found = all.filter(isWanted);
  for (const id of rows.keys()) if (!runs.has(id)) rows.delete(id);
  const shown = PARTS.map((name) => {
    const some = found.filter((run) => partOf(run, time) === name);
    return some.length ? part(name, some, time) : null;
  });
  replace($("list"), shown.filter(Boolean));
  mark();

  const count = (test) => all.filter(test).length;
  const [asks, works, unread] = [count((run) => run.asks), count((run) => run.status === "running" && !run.asks), count((run) => run.unread)];
  const sum = [
    asks && (asks === 1 ? "1 needs you" : `${asks} need you`),
    works && `${works} working`,
    unread && `${unread} unread`,
  ].filter(Boolean);
  $("sum").textContent = sum.join(", ") || "Nothing needs you";
  $("sum").hidden = !all.length;
  document.title = asks ? `(${asks}) gratefulagents` : "gratefulagents";

  $("find").hidden = !all.length;
  $("none").hidden = found.length > 0;
  if (!all.length) {
    $("none").replaceChildren(
      face("greets"),
      el("h2", {}, "No runs yet"),
      el("p", {}, "Say below what should get done, and your Mac gets to work on it."),
    );
  } else if (!found.length) {
    $("none").replaceChildren(el("p", {}, "No run fits that."), button("quietly", stopFinding, "Show all runs"));
  }
}

/** Say on the app's icon that `count` have something new. Phones show that where
    the user allows notifications. */
function badge(count) {
  if (count === badged) return;
  badged = count;
  const shown = count ? navigator.setAppBadge?.(count) : navigator.clearAppBadge?.();
  shown?.catch(() => {});
}
// One that came while this was out of sight may have changed it.
document.addEventListener("visibilitychange", () => (badged = null));

/** Put `nodes` in `list`, touching nothing if they are there already. */
function replace(list, nodes) {
  const same = nodes.length === list.children.length && nodes.every((node, at) => node === list.children[at]);
  if (!same) list.replaceChildren(...nodes);
}

function part(name, some, time) {
  let known = parts.get(name);
  if (!known) {
    const list = el("ul", {});
    const all = name === UNREAD && button("quietly", readAll, "Mark all read");
    const node = el("section", { className: "part" }, el("header", {}, el("h2", {}, name), all), list);
    node.classList.toggle("needs", name === NEEDS);
    parts.set(name, (known = { node, list }));
  }
  replace(known.list, some.map((run) => row(run, time)));
  return known.node;
}

function row(run, time) {
  const { id, title, project, status, asks, unread, words, updated_at } = run;
  const when = ago(updated_at, time);
  // What ended by itself or was stopped says so, rather than what it did last.
  const ended = ["interrupted", "limit", "stopped", "moved"].includes(status) && !asks;
  const says = (!ended && run.says) || (words && sentence(words)) || "";
  const said = JSON.stringify([title, project, status, asks, unread, says, when]);
  const known = rows.get(id);
  if (known?.said === said) return known.node;
  const how = mood(run);
  const heard = { asks: "Needs your answer.", works: "Working.", done: "Unread.", out: sentence(words ?? "failed") }[how];
  const link = el(
    "a",
    { className: `run ${how}`, href: `#/${id}` },
    face(how, id),
    el("span", { className: "name" }, title),
    el("time", {}, when),
    el(
      "span",
      { className: "says" },
      heard && el("span", { className: "unseen" }, heard, " "),
      project && el("b", {}, project),
      el("span", {}, says),
    ),
  );
  // Beside one that is open, another takes its place.
  leads(link, () => isWide() && !!open().run);
  const node = el("li", {}, link);
  rows.set(id, { said, node });
  return node;
}

/** Say in the list what is open, and there how many others need the user. */
export function mark() {
  const { run } = open();
  for (const link of $("list").querySelectorAll("a")) {
    if (link.hash === `#/${run}`) link.setAttribute("aria-current", "page");
    else link.removeAttribute("aria-current");
  }
  const others = [...runs.values()].filter(({ id, asks }) => asks && id !== run).length;
  $("others").textContent = others;
  $("others").hidden = !others;
  $("leave").ariaLabel = others ? `All runs, ${others} ${others === 1 ? "needs" : "need"} you` : "All runs";
}

async function readAll() {
  const unread = [...runs.values()].filter((run) => run.unread);
  for (const run of unread) runs.set(run.id, { ...run, unread: false });
  showRuns();
  // What does not get there comes back with the next change.
  await Promise.allSettled(unread.map(({ id }) => tell(`/remote/runs/${id}/seen`)));
}

leads($("begin"), () => isWide() && !!open().run);

// They are told by the time that passed, and by the day.
setInterval(showRuns, 30_000);

// The name of the Mac is large at the top, and small once that is out of view.
new IntersectionObserver(
  ([{ isIntersecting: seen, boundingClientRect: place }]) =>
    $("home").classList.toggle("scrolled", !seen && place.height > 0),
  { root: $("runs"), rootMargin: "-40px 0px 0px" },
).observe($("place"));

// Looking for one.

function isWanted({ title, project, says, words, asks }) {
  if (!finding) return true;
  if (finding.project !== null && project !== finding.project) return false;
  const all = `${title} ${project} ${says ?? ""} ${asks ? NEEDS : (words ?? "")}`.toLowerCase();
  return finding.words.every((word) => all.includes(word));
}

function find() {
  finding = { words: [], project: null };
  $("finder").hidden = false;
  $("head").hidden = true;
  $("home").classList.add("finds");
  $("runs").scrollTop = 0;
  showProjects();
  $("query").focus();
}

function stopFinding() {
  finding = null;
  $("query").value = "";
  $("finder").hidden = true;
  $("head").hidden = false;
  $("home").classList.remove("finds");
  showRuns();
  $("find").focus();
}

function showProjects() {
  const all = [...new Set([...runs.values()].map(({ project }) => project))].filter(Boolean);
  $("projects").hidden = all.length < 2;
  $("projects").replaceChildren(
    ...all.map((project) => {
      const chip = button("chip", () => {
        finding.project = finding.project === project ? null : project;
        showProjects();
        showRuns();
      }, icon("folder"), project);
      chip.ariaPressed = finding.project === project;
      return chip;
    }),
  );
}

$("find").addEventListener("click", find);
$("found").addEventListener("click", stopFinding);
$("query").addEventListener("input", () => {
  finding.words = $("query").value.toLowerCase().split(/\s+/).filter(Boolean);
  showRuns();
});
$("query").addEventListener("keydown", (event) => {
  if (event.key === "Escape") stopFinding();
  // What is found is there already. This puts the keyboard away.
  if (event.key === "Enter") $("query").blur();
});
