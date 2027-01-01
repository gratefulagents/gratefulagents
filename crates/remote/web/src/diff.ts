// What changed, line by line: as Git writes it, and as an agent's patch does.

import type { ChangedFile, Comment, Side } from "./wire.ts";

/** A line that was added, removed, or is as it was, with its number then and
    now if those are known. */
export type Line = { sign: "+" | "-" | " "; was?: number; is?: number; text: string };

export type Hunk = {
  /** What it is in, such as a function. */
  about: string;
  /** How many lines come between it and the one before. */
  between: number;
  lines: Line[];
};

const isSign = (sign: string | undefined): sign is Line["sign"] => sign === "+" || sign === "-" || sign === " ";

/** The parts of `diff`, which is of one file. */
export function hunks(diff: string): Hunk[] {
  const all: Hunk[] = [];
  let [was, is] = [1, 1];
  for (const line of diff.split("\n")) {
    const [, from, to, about = ""] = line.match(/^@@ -(\d+)(?:,\d+)? \+(\d+)(?:,\d+)? @@ ?(.*)$/) ?? [];
    if (from !== undefined) {
      all.push({ about, between: Math.max(0, Number(to) - is), lines: [] });
      [was, is] = [Number(from), Number(to)];
      continue;
    }
    const [sign, text] = [line[0], line.slice(1)];
    const last = all.at(-1);
    if (!last || !isSign(sign)) continue;
    if (sign === "+") last.lines.push({ sign, is: is++, text });
    else if (sign === "-") last.lines.push({ sign, was: was++, text });
    else last.lines.push({ sign, was: was++, is: is++, text });
  }
  return all;
}

/** Up to how many lines a file is open at first, and how many that may be of
    all of them. */
const SHORT = 300;
const OPEN = 1000;

/** Which of `files` are open: as they are by now in `opens`, and else by how
    long they are. */
export function opened(files: Pick<ChangedFile, "path" | "lines">[], opens: ReadonlyMap<string, boolean>) {
  if (files.every(({ path }) => opens.has(path))) return opens;
  const now = new Map(opens);
  let all = 0;
  for (const { path, lines } of files) {
    const [added, removed] = lines ?? [0, 0];
    const long = added + removed;
    const isOpen = opens.get(path) ?? (long <= SHORT && all + long <= OPEN);
    if (isOpen) all += long;
    now.set(path, isOpen);
  }
  return now;
}

/** A part of an agent's patch: what is done to a file, where in it, or how. */
export type Part =
  | { is: "file"; does: string; path: string }
  | { is: "gap"; about: string }
  | { is: "lines"; path: string; lines: Line[] };

const DOES: Record<string, string> = { Add: "New file", Update: "Edit", Delete: "Delete" };

export function patched(patch: string): Part[] {
  const all: Part[] = [];
  let path = "";
  for (const line of patch.split("\n")) {
    const sign = line[0];
    if (isSign(sign)) {
      const one: Line = { sign, text: line.slice(1) };
      const last = all.at(-1);
      if (last?.is === "lines") last.lines.push(one);
      else all.push({ is: "lines", path, lines: [one] });
      continue;
    }
    const [, does = "", name] = line.match(/^\*\*\* (?:(\w+) File: |Move to: )(.*)$/) ?? [];
    if (name !== undefined) {
      path = name;
      all.push({ is: "file", does: DOES[does] ?? "Move to", path });
    } else if (line.startsWith("@@")) {
      const about = line.replace(/^@@ ?/, "");
      if (about) all.push({ is: "gap", about });
    } else if (line && !/^\*\*\* (Begin|End) Patch$/.test(line)) {
      // Nothing of what would be allowed is left out.
      all.push({ is: "gap", about: line });
    }
  }
  return all;
}

/** The files that `patch` names. */
export const namedIn = (patch: string) => patched(patch).flatMap((part) => (part.is === "file" ? [part.path] : []));

// Which lines those are that the user says something about.

/** Which line one is, as Rust has it: in the file as it is, or as it was. */
export const sideOf = ({ sign, was = 0, is = 0 }: Line): Side => (sign === "-" ? { was } : { is });

const numberOf = (side: Side) => ("is" in side ? side.is : side.was);
export const isSide = (one: Side, other: Side) => "is" in one === "is" in other && numberOf(one) === numberOf(other);

/** Which lines those are, as the user counts them. */
export function linesTold({ from, to }: { from: Side; to: Side }) {
  const [one, other] = [numberOf(from), numberOf(to)];
  if (isSide(from, to)) return `Line ${one}`;
  return `Lines ${Math.min(one, other)}–${Math.max(one, other)}`;
}

/** After which of `lines` each of `comments` goes. Without its line, which may
    have changed since, it is at -1. */
export function placed(comments: Comment[], lines: Line[]) {
  const all = new Map<number, Comment[]>();
  for (const comment of comments) {
    const at = lines.findLastIndex((line) => isSide(sideOf(line), comment.lines.to));
    all.set(at, [...(all.get(at) ?? []), comment]);
  }
  return all;
}

/** What `lines` say, as a comment on them has it. */
export const quotedOf = (lines: Line[]) =>
  lines.map(({ sign, text }) => `${sign === "-" ? "-" : " "}${text}`).join("\n");

/** The lines `quoted` of a diff without the room that all of them have before
    them, and with their signs only if those tell them apart. */
export function trimmed(quoted: string) {
  const all = quoted.split("\n");
  const least = Math.min(...all.map((line) => line.slice(1).search(/\S|$/)));
  const signed = all.some((line) => line[0] === "-");
  return all.map((line) => (signed ? line[0] : "") + line.slice(1 + least)).join("\n");
}
