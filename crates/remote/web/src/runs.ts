// The runs, as the Mac lists them.

import { isNews } from "./list.ts";
import { now, tell } from "./net.ts";
import { store, useStore } from "./store.ts";
import type { Listed, Run } from "./wire.ts";

/** All of them, by their ids. */
export const runs = store<ReadonlyMap<string, Run>>(new Map());
/** Where they are, and whose they are if that is not plain by the place. */
export const owner = store<{ place: string; user: string | null }>({ place: "", user: null });

export const useRun = (id: string | null) => useStore(runs).get(id ?? "");

/** Take in what changed about them, or with a `place` all of them. */
export function takeRuns({ place, user = null, runs: changed, gone }: Listed) {
  if (place !== undefined) {
    owner.set({ place, user });
    // Each user of a Mac has an icon on the phone, by this name.
    document.querySelector("meta[name=apple-mobile-web-app-title]")?.setAttribute("content", user || "gratefulagents");
  }
  const all = new Map(place === undefined ? runs.get() : []);
  for (const run of changed) all.set(run.id, run);
  for (const id of gone) all.delete(id);
  runs.set(all);
}

/** Take all of them as read. */
export async function readAll() {
  const unread = [...runs.get().values()].filter((run) => run.unread);
  runs.set(new Map([...runs.get()].map(([id, run]) => [id, run.unread ? { ...run, unread: false } : run])));
  // What does not get there comes back with the next change.
  await Promise.allSettled(unread.map(({ id }) => tell(`/remote/runs/${id}/seen`)));
}

/** How many of them the app's icon says have something new. */
let badged: number | null = null;

runs.follow(() => {
  const all = [...runs.get().values()];
  const asks = all.filter((run) => run.asks).length;
  document.title = asks ? `(${asks}) gratefulagents` : "gratefulagents";
  // Phones show that where the user allows notifications.
  const count = all.filter(isNews).length;
  if (count === badged) return;
  badged = count;
  const shown = count ? navigator.setAppBadge?.(count) : navigator.clearAppBadge?.();
  shown?.catch(() => {});
});
// One that came while this was out of sight may have changed it.
document.addEventListener("visibilitychange", () => (badged = null));

/** What time it is, by the half minute: they are told by the time that passed. */
export const minute = store(now());
export const refresh = () => minute.set(now());
setInterval(refresh, 30_000);
