// Whether the user is there, and what they have before them.

import { isWide, isWidest } from "./device.ts";
import { place } from "./route.ts";

/** For how long after they touched the page the user is taken to be there, and
    how soon they are once they come back to it. */
const THERE = 5_000;
const COMES = 1_500;

let touchedAt = 0;
let thereAt = Date.now();
/** What is done as soon as they are. */
const waits = new Set<() => void>();

/** When they last touched the page. */
export const lastTouch = () => touchedAt;

export const isVisible = () => document.visibilityState === "visible";
export const isThere = () => isVisible() && Date.now() - thereAt < THERE;

function there() {
  thereAt = Date.now();
  for (const act of [...waits]) {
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
let coming: ReturnType<typeof setTimeout>;
document.addEventListener("visibilitychange", () => {
  thereAt = 0;
  clearTimeout(coming);
  if (isVisible()) coming = setTimeout(there, COMES);
});

/** Do `act` once the user is there. Returns what calls that off. */
export function whenThere(act: () => void) {
  if (isThere()) act();
  else waits.add(act);
  return () => void waits.delete(act);
}

/** Which screens lie beneath another. */
export function covered() {
  const { run, changes, subagent } = place.get();
  const beside = changes || !!subagent;
  return { list: !!run && !isWide(), run: isWide() ? beside && !isWidest() : !run || beside, beside: !beside };
}

/** Whether the conversation of the run `id` is what they have before them. */
export const isInView = (id: string) => place.get().run === id && !covered().run;

/** Whether they see the run `id` in the list. */
export function isListed(id: string) {
  const row = document.querySelector(`#list [href="#/${id}"]`);
  if (!row) return false;
  const { left, top, width, height } = row.getBoundingClientRect();
  return row.contains(document.elementFromPoint(left + width / 2, top + height / 2));
}
