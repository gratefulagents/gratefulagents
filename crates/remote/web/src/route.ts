// Getting around. Every screen has an address, so that the phone's own way
// back works and a notification can name a run. The `back` of a step in the
// history is the address one step before it, where it was opened from.

import type { MouseEvent } from "react";
import { store } from "./store.ts";

export type Place = {
  /** The run with that id or a "new" one, if one is open. */
  run: string | null;
  /** What is open beside it: its changes, or one of its subagents. */
  changes: boolean;
  subagent: string | null;
  /** Whether the user got there by a tap on the page. Then it moves into view.
      The phone's own way back moves the screen itself. */
  tapped: boolean;
};

type Step = { back?: string; over?: boolean } | null;
const step = () => history.state as Step;

export function read(hash: string, tapped = false): Place {
  const parts = hash.match(/^#\/([\w-]+)(?:\/(changes)|\/subagents\/([\w.-]+))?$/);
  return { run: parts?.[1] ?? null, changes: !!parts?.[2], subagent: parts?.[3] ?? null, tapped };
}

export const place = store(read(location.hash));

/** What is told before another place is shown, to close what lies over it. */
const leaving = new Set<() => void>();
export const onLeave = (act: () => void) => {
  leaving.add(act);
  return () => leaving.delete(act);
};

function arrive(tapped: boolean) {
  for (const act of [...leaving]) act();
  place.set(read(location.hash, tapped));
}

/** Whether the way back that is under way was tapped on the page. */
let tapped = false;
addEventListener("popstate", () => {
  const was = tapped;
  tapped = false;
  arrive(was);
});

/** Go on to `to`, or have it take the place of what is open. */
export function go(to: string, instead = false) {
  if (instead) history.replaceState({ ...step(), over: false }, "", to);
  else history.pushState({ back: location.hash || "#/" }, "", to);
  arrive(true);
}

/** Go back to `to`, whether or not that is where this was opened from. */
export function leave(to: string) {
  if (step()?.back !== to) return go(to, true);
  tapped = true;
  history.back();
}

/** Take a step for what is shown over the page, as phones have a gesture to
    go back from it. */
export const stepOver = () => history.pushState({ ...step(), over: true }, "");

/** That is over, so its step is taken back unless it was already. Where
    browsers can, they skip those that were taken in what was shown. */
export function stepBack() {
  if (!step()?.over) return;
  const { navigation } = window as { navigation?: { back: () => void } };
  (navigation ?? history).back();
}

/** What a link to `to` does as it is clicked: open that right here, in place of
    what is open if `instead` says so. */
export const leads = (to: string, instead: () => boolean = () => false) => ({
  href: to,
  onClick(event: MouseEvent) {
    if (event.metaKey || event.ctrlKey || event.shiftKey) return;
    event.preventDefault();
    go(to, instead());
  },
});
