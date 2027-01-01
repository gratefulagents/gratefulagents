// How the list of runs is parted, summed up and searched.

import type { Project, Run } from "./wire.ts";
import { daysAgo } from "./words.ts";

/** What the list is parted into, in that order. */
const PARTS = [
  "Project conversation",
  "Needs you",
  "Working",
  "Unread",
  "Today",
  "Yesterday",
  "Past week",
  "Older",
] as const;
export type Part = (typeof PARTS)[number];

/** Whether it has something for the user that they have not seen to yet. */
export const isNews = (run?: Run) => !!run && (run.asks || run.unread);

/** Whether it is at work, or would be if it were answered. */
export const atWork = (run?: Pick<Run, "status"> | null) => run?.status === "running" || run?.status === "asking";

export function partOf(run: Run, now: number): Part {
  if (run.asks) return "Needs you";
  if (run.status === "running") return "Working";
  if (run.unread) return "Unread";
  const days = daysAgo(run.updated_at, now);
  if (days < 2) return days < 1 ? "Today" : "Yesterday";
  return days < 7 ? "Past week" : "Older";
}

/** `runs` as they are listed: in parts, the newest first. That which steers a
    `project` comes before the others, unless it needs the user. */
export function parted(runs: Iterable<Run>, now: number, project?: Project | null) {
  const parts = new Map<Part, Run[]>(PARTS.map((name) => [name, []]));
  const newest = [...runs].sort((one, other) => other.updated_at - one.updated_at || (one.id < other.id ? 1 : -1));
  for (const run of newest) {
    const steers = run.id === project?.coordinator && !run.asks;
    parts.get(steers ? "Project conversation" : partOf(run, now))?.push(run);
  }
  return [...parts].filter(([, some]) => some.length);
}

/** Those of the `runs` that are part of `project`. */
export const runsOf = ({ runs: own, coordinator }: Project, runs: ReadonlyMap<string, Run>) =>
  [coordinator, ...own].flatMap((id) => runs.get(id ?? "") ?? []);

/** The projects that have any of the `runs`, the last used first. */
export function used(projects: Project[], runs: ReadonlyMap<string, Run>) {
  const last = (project: Project) => Math.max(...runsOf(project, runs).map((run) => run.updated_at));
  const some = projects.filter((project) => runsOf(project, runs).length);
  return some.sort((one, other) => last(other) - last(one));
}

/** How they are, all in all. */
export function summed(runs: Iterable<Run>) {
  const all = [...runs];
  const asks = all.filter((run) => run.asks).length;
  const works = all.filter((run) => run.status === "running" && !run.asks).length;
  const unread = all.filter((run) => run.unread).length;
  const parts = [
    asks && (asks === 1 ? "1 needs you" : `${asks} need you`),
    works && `${works} working`,
    unread && `${unread} unread`,
  ];
  return parts.filter(Boolean).join(", ") || "Nothing needs you";
}

/** Whether all of the `words` the user looks for are about `run`. */
export function fits({ title, project, says, words, asks }: Run, wanted: string) {
  const all = `${title} ${project} ${says ?? ""} ${asks ? "needs you" : (words ?? "")}`.toLowerCase();
  return wanted
    .toLowerCase()
    .split(/\s+/)
    .every((word) => all.includes(word));
}
