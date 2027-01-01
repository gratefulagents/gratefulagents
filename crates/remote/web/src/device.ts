// What this is shown on.

import { useSyncExternalStore } from "react";

const is = (query: string) => matchMedia(query).matches;

/** Whether there is a keyboard, rather than one on the screen. */
export const hasKeys = () => is("(hover: hover) and (pointer: fine)");

/** Whether the user would rather have nothing move by itself. */
export const isStill = () => is("(prefers-reduced-motion: reduce)");

const WIDE = "(min-width: 48rem)";
const WIDEST = "(min-width: 68rem)";

/** Whether there is room for the list beside a run, and for one thing more. */
export const isWide = () => is(WIDE);
export const isWidest = () => is(WIDEST);

function useMedia(query: string) {
  return useSyncExternalStore(
    (hear) => {
      const list = matchMedia(query);
      list.addEventListener("change", hear);
      return () => list.removeEventListener("change", hear);
    },
    () => is(query),
  );
}
export const useWide = () => useMedia(WIDE);
export const useWidest = () => useMedia(WIDEST);

/** What the user knows this device as. An iPad says that it is a Mac. */
export function device() {
  const { userAgent, maxTouchPoints } = navigator;
  const says = (what: string) => userAgent.includes(what);
  if (says("iPhone")) return "iPhone";
  if (says("iPad") || (says("Macintosh") && maxTouchPoints > 1)) return "iPad";
  if (says("Android")) return says("Mobile") ? "Android phone" : "Android tablet";
  return says("Macintosh") ? "Mac" : "browser";
}

/** Whether this was opened from the Home Screen, which only iOS says. */
export const standalone = () => (navigator as { standalone?: boolean }).standalone;
