// Starting a run: where and with what it works.

import { folders, models, projects } from "./known.ts";
import { isAway, tell } from "./net.ts";
import { planned, type Wish } from "./planned.ts";
import { go, place } from "./route.ts";
import { runs } from "./runs.ts";
import { keep, kept, store } from "./store.ts";
import { draftOf, send, type Written, write, wrong } from "./writing.ts";

/** How long a run may take to start, as it may need a copy of a big folder. */
const STARTING = 300_000;
const UNCLEAR = "It’s not clear whether this started. If it did, it opens here in a moment. If not, send it again.";

export const wish = store<Wish>(kept("new", {}));
wish.follow(() => keep("new", wish.get()));

export function choose(what: Wish) {
  wish.set({ ...wish.get(), ...what });
  wrong("new", "");
}

/** An id that sorts by when it was made, as those made on the Mac do. */
export function newId() {
  const now = Date.now().toString(16).padStart(12, "0");
  return `${now.slice(0, 8)}-${now.slice(8)}-7${crypto.randomUUID().slice(15)}`;
}

/** Start a run with what is written for one. */
export const start = () =>
  send(
    "new",
    async ({ text, images }: Written) => {
      const all = folders.get().now?.folders ?? [];
      const mine = projects.get().now?.projects ?? null;
      const { folder, project, copy, model, effort } = planned(wish.get(), all, models.get().now, mine);
      const others = { copy, model, effort, project: project?.id };
      const what = JSON.stringify([folder?.path, others, text, images.map((image) => image.length)]);
      const { sent } = wish.get();
      const id = sent?.what === what ? sent.id : newId();
      wish.set({ ...wish.get(), sent: { id, what } });
      try {
        await tell("/remote/runs", { ...others, id, folder: folder?.path ?? null, text, images }, STARTING);
      } catch (error) {
        // The list may have said by now that it is there.
        if (wish.get().sent?.id !== id) return;
        if (isAway(error)) throw new Error(UNCLEAR);
        // Its project may be gone by now.
        void projects.learn();
        throw error;
      }
      started(id);
    },
    true,
  );

/** The run `id` is there: go on to it. What it thinks with stays chosen for the
    next one, as in the app. */
function started(id: string) {
  const { model, effort, sent } = wish.get();
  if (sent?.id !== id) return;
  wish.set({ model, effort });
  if (place.get().run === "new") go(`#/${id}`, true);
}

// The list may have the one that was sent before its answer comes, or once this
// page was gone before it did.
runs.follow(() => {
  const { sent } = wish.get();
  if (!sent || !runs.get().has(sent.id)) return;
  started(sent.id);
  if (!draftOf("new").get().sends) write("new", { text: "" });
});
