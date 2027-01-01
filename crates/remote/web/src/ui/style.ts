import { type ClassValue, clsx } from "clsx";
import { extendTailwindMerge } from "tailwind-merge";

// It has to know our own sizes, or takes them for colours.
const merge = extendTailwindMerge({
  extend: { theme: { text: ["code", "tiny", "small", "title", "large"], breakpoint: ["wide", "widest"] } },
});

/** `classes` as one, where a later one goes before another for the same. */
export const cn = (...classes: ClassValue[]) => merge(clsx(classes));
