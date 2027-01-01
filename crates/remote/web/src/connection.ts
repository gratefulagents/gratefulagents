// Letting this device in, and following the list of runs.

import { takeNews } from "./banners.tsx";
import { checkBell, tidy } from "./bell.ts";
import { device } from "./device.ts";
import { automations, forget, models, projects } from "./known.ts";
import { type Following, follow, Trouble, tell, told } from "./net.ts";
import { reach } from "./reach.ts";
import { refresh, runs, takeRuns } from "./runs.ts";
import { store } from "./store.ts";
import { closeSheets } from "./ui/sheet.tsx";
import type { Listed } from "./wire.ts";
import { isWriting } from "./writing.ts";

/** What is in the way of the runs, unless they are "open". */
export type Door =
  | { is: "connecting" | "open" }
  | { is: "away"; why: string }
  /** It is not let in, and why that did not work if it was tried. */
  | { is: "locked"; why?: string };

export const door = store<Door>({ is: "connecting" });
const isOpen = () => door.get().is === "open";

const build = document.querySelector<HTMLMetaElement>("meta[name=build]")?.content;

/** The code in a link to connect with, or in what was pasted for one. */
export const codeIn = (link: string) => link.trim().match(/(?:^|#pair=)([0-9a-f]{64})$/)?.[1] ?? null;

let list: Following | null = null;
/** A code to connect with, until it is known whether this needs one. */
let code = given();

/** The code in the address, which is not left where it could be seen or kept. */
function given() {
  if (!location.hash.startsWith("#pair=")) return null;
  const code = codeIn(location.hash);
  history.replaceState(null, "", "#/");
  return code;
}

export function start() {
  list?.stop();
  if (!isOpen()) door.set({ is: "connecting" });
  list = follow(() => "/remote/runs", take, trouble);
}

function trouble(trouble: Trouble | null) {
  if (trouble?.kind === "no") {
    const had = code;
    code = null;
    list?.stop();
    return void (had ? connect(had) : lock());
  }
  if (trouble && !isOpen()) return door.set({ is: "away", why: trouble.message });
  reach.set(trouble?.message ?? null);
  if (trouble) return;
  // They may have changed meanwhile, or never came.
  void models.learn();
  void learnMore();
  void checkBell();
}

/** What runs are part of changes seldom, and nobody says when. */
export const learnMore = () => Promise.all([projects.learn(), automations.learn()]);

function take(now: Listed) {
  code = null;
  if (now.page && now.page !== build && renew(now.page)) return;
  const isNew = now.page === undefined && now.runs.some(({ id }) => !runs.get().has(id));
  takeRuns(now);
  if (!isOpen()) door.set({ is: "open" });
  // One may be of a project, or an automation started it.
  if (isNew) void learnMore();
  takeNews(now.news);
  void tidy(!!now.page);
}

/** The app was updated: load its page, unless something is being written. */
function renew(page: string) {
  if (import.meta.env.DEV || isWriting() || sessionStorage.getItem("renewed") === page) return false;
  sessionStorage.setItem("renewed", page);
  location.reload();
  return true;
}

/** This device is let in no more. */
export function lock(why?: string) {
  list?.stop();
  list = null;
  // Nothing of the runs stays here, nor is counted or told any more.
  takeRuns({ place: "", runs: [], gone: [], news: [] });
  takeNews([]);
  forget();
  void tidy();
  closeSheets();
  reach.set(null);
  door.set({ is: "locked", why });
}

export async function connect(code: string) {
  door.set({ is: "connecting" });
  try {
    await tell("/remote/pair", { code, name: device() });
    start();
  } catch (error) {
    const used = "That link was used already, or is over 10 minutes old. Get a new one on your Mac.";
    lock(error instanceof Trouble && error.kind === "no" ? used : told(error));
  }
}

// A link that is opened where this is open already loads nothing anew.
addEventListener("hashchange", () => {
  const code = given();
  if (code && !isOpen()) void connect(code);
});

/** How often it was looked whether all is still followed, as after the phone was
    locked, which lets go of its connections. */
export const checks = store(0);

function check() {
  if (document.visibilityState !== "visible") return;
  list?.check();
  if (!isOpen()) return;
  refresh();
  void learnMore();
  checks.set(checks.get() + 1);
}
document.addEventListener("visibilitychange", check);
addEventListener("online", check);
addEventListener("pageshow", check);
