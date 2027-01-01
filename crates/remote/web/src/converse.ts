// Following a conversation.

import { type Following, follow, tell } from "./net.ts";
import { runs } from "./runs.ts";
import { type Store, store } from "./store.ts";
import { isLive, NOTHING, type Talk, taken } from "./talk.ts";
import type { Change, Run } from "./wire.ts";

/** How many rows more are asked for at a time. */
const EARLIER = 120;

/** The address of the run `id` on the Mac. */
export const at = (id: string) => `/remote/runs/${id}`;

/** The subagents and commands that the user stopped, by "<run>/<id>", until
    they say that they are. */
export const stopping = store<ReadonlySet<string>>(new Set());

function isStopping(key: string, on: boolean) {
  if (stopping.get().has(key) === on) return;
  const all = new Set(stopping.get());
  if (on) all.add(key);
  else all.delete(key);
  stopping.set(all);
}

/** Stop that one of the run alone. The rest goes on. */
export async function stop(run: string, kind: "subagents" | "commands", id: string) {
  isStopping(`${run}/${id}`, true);
  try {
    await tell(`${at(run)}/${kind}/${id}/stop`);
  } catch (error) {
    isStopping(`${run}/${id}`, false);
    throw error;
  }
}

export type Conversation = {
  /** The run, and which of its subagents if it is of one. */
  id: string;
  subagent: string | null;
  talk: Store<Talk>;
  /** What the user sent that is on its way there. */
  sent: Store<string>;
  /** Follow it, until what this returns ends that. */
  start: () => () => void;
  check: () => void;
  /** Ask for what came before. */
  earlier: () => void;
  /** Have `by` make each change, as to leave what is in view where it is. */
  holds: (by: (change: () => void) => void) => void;
  /** Take in what the user did, before the Mac says so. */
  know: (run: Partial<Run>) => void;
  /** What the user opened in it, which stays so as it is drawn anew. */
  opened: Set<string>;
};

/** The conversation of the run `id`, or of one of its subagents. */
export function converse(id: string, subagent: string | null = null): Conversation {
  const path = subagent ? `${at(id)}/subagents/${subagent}` : at(id);
  // At first it is as the list has it.
  const talk = store<Talk>({ ...NOTHING, run: runs.get().get(id) ?? null });
  /** Whether all of it comes again, and from which row on, if from another. */
  let anew = true;
  let wanted: number | null = null;
  let following: Following | null = null;
  let hold = (change: () => void) => change();

  function take(change: Change) {
    for (const one of [...(change.subagents ?? []), ...(change.commands ?? [])]) {
      if (!isLive(one)) isStopping(`${id}/${one.id}`, false);
    }
    const now = taken(talk.get(), change, anew);
    anew = false;
    if (change.rows) wanted = null;
    hold(() => talk.set(now));
  }

  return {
    id,
    subagent,
    talk,
    sent: store(""),
    opened: new Set(),
    start() {
      following = follow(
        () => {
          anew = true;
          const { first } = talk.get();
          return first === null ? path : `${path}?from=${wanted ?? first}`;
        },
        take,
        (trouble) => {
          // The list says what else is wrong.
          if (trouble?.kind !== "said") return;
          talk.set({ ...NOTHING, run: talk.get().run, gone: trouble.message });
        },
      );
      return following.stop;
    },
    check: () => following?.check(),
    earlier() {
      const { first } = talk.get();
      if (!first || wanted !== null) return;
      wanted = Math.max(0, first - EARLIER);
      following?.again();
    },
    holds(by) {
      hold = by;
    },
    know(what) {
      const now = talk.get();
      if (now.run) talk.set({ ...now, run: { ...now.run, ...what } });
    },
  };
}
