// A conversation as far as it is here: a run's, or that of one of its
// subagents.

import type { Change, Command, Now, Pull, Question, Row, Run, Step, Subagent } from "./wire.ts";

/** A row, by a key that stays the same for as long as it is the same thing. */
export type Shown = { key: number; row: Row };

export type Talk = {
  run: Run | null;
  /** The number of the first row that is here, or null until there are any. */
  first: number | null;
  rows: Shown[];
  /** The blocks of the reply being written. */
  live: string[];
  now: Now;
  waiting: string[];
  plan: Step[];
  /** Those of the run, in the order they were started. */
  subagents: ReadonlyMap<string, Subagent>;
  commands: ReadonlyMap<string, Command>;
  pulls: Pull[];
  /** Why there is nothing to see of it, such as that it was deleted. */
  gone: string;
};

export const NOTHING: Talk = {
  run: null,
  first: null,
  rows: [],
  live: [],
  now: { since: null, says: null },
  waiting: [],
  plan: [],
  subagents: new Map(),
  commands: new Map(),
  pulls: [],
  gone: "",
};

/** `talk` with what is new in `change`. That is `all` there is, once it was
    asked for anew: what it does not say is not so any more. */
export function taken(talk: Talk, change: Change, all: boolean): Talk {
  const from = all ? { ...NOTHING, run: talk.run, first: talk.first, rows: talk.rows } : talk;
  const { run, live, now, waiting, plan, pulls } = change;
  const rows = change.rows ?? (all ? { at: 0, now: [] } : null);
  return {
    ...from,
    ...(rows && takenRows(from, rows)),
    run: run ?? from.run,
    live: live ? [...from.live.slice(0, live.at), ...live.now] : from.live,
    now: now ?? from.now,
    waiting: waiting ?? from.waiting,
    plan: plan ?? from.plan,
    pulls: pulls ?? from.pulls,
    subagents: takenAll(from.subagents, change.subagents),
    commands: takenAll(from.commands, change.commands),
    gone: "",
  };
}

let last = 0;

/** The rows with a tail of them in place of what was there. Those that say the
    same stay as they are, also where fewer come before them now, as when a turn
    is over. */
function takenRows({ first, rows }: Talk, { at, now }: NonNullable<Change["rows"]>) {
  const isAll = first === null || at < first;
  const start = isAll ? 0 : at - first;
  const old = rows.slice(start);
  const find = (is: (old: Row) => boolean) => {
    const at = old.findIndex(({ row }) => is(row));
    return at < 0 ? undefined : old.splice(at, 1)[0];
  };
  // What says the same goes before what is only the same thing.
  const same = now.map((row) => {
    const said = JSON.stringify(row);
    return find((old) => JSON.stringify(old) === said);
  });
  const tail = now.map((row, at) => same[at] ?? { key: find((old) => isSame(old, row))?.key ?? ++last, row });
  return { first: isAll ? at : first, rows: [...rows.slice(0, start), ...tail] };
}

/** Whether both are about the same thing, which says something else by now. */
function isSame(one: Row, other: Row) {
  if ("id" in one && "id" in other) return one.is === other.is && one.id === other.id;
  // A reply is told apart from the others only once it ended its turn.
  return one.is === "reply" && other.is === "reply" && one.html === other.html;
}

function takenAll<T extends { id: string; when: string }>(all: ReadonlyMap<string, T>, some?: T[]) {
  if (!some?.length) return all;
  const now = new Map(all);
  for (const one of some) {
    if (one.when === "gone") now.delete(one.id);
    else now.set(one.id, one);
  }
  return now;
}

/** What it waits for the user to allow: the last that is asked. */
export function asked({ rows }: Talk): Question | null {
  const last = rows.findLast(({ row }) => row.is === "asked")?.row;
  return last?.is === "asked" ? last : null;
}

/** What is done now, in a word or two if nobody says more. */
export function doing({ rows, live, now }: Talk) {
  if (live.length) return "Writing";
  return now.says ?? (rows.some(({ row }) => row.is === "call" && row.state === "now") ? "Working" : "Thinking");
}

export const isLive = ({ how }: Pick<Subagent, "how">) => how === "working" || how === "waiting";
