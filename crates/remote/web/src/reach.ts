import { store } from "./store.ts";

/** Why the Mac cannot be reached now, or null while it can. */
export const reach = store<string | null>(null);
reach.follow(() => document.documentElement.toggleAttribute("data-lost", reach.get() !== null));
