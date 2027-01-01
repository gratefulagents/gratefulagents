// How the page tells of numbers, times and names.

export const sentence = (words: string) => words.charAt(0).toUpperCase() + words.slice(1);

export const count = (number: number) => number.toLocaleString("en");

/** `number` of what one is called `one`. */
export const many = (number: number, one: string) => `${count(number)} ${one}${number === 1 ? "" : "s"}`;

/** Text with what could hide or reorder part of it written out, as Rust's
    `visible` does it. */
export const visible = (text: string) =>
  text.replace(/[\p{Cc}\p{Cf}\u2028\u2029]/gu, (letter) =>
    letter === "\n" || letter === "\t" ? letter : `\\u{${letter.codePointAt(0)?.toString(16)}}`,
  );

/** The name of the file at `path`, and the folder it is in. */
export function named(path: string): [string, string] {
  const name = path.split("/").pop() ?? path;
  return [name, path.slice(0, -name.length - 1)];
}

const MINUTE = 60_000;
const HOUR = 60 * MINUTE;
const DAY = 24 * HOUR;

/** How many midnights ago `then` was. */
export function daysAgo(then: number, now: number) {
  const day = (at: number) => new Date(at).setHours(0, 0, 0, 0);
  return Math.round((day(now) - day(then)) / DAY);
}

/** How long before `now` `then` was, in a few letters. */
export function ago(then: number, now: number) {
  const past = now - then;
  if (past < MINUTE) return "now";
  if (past < HOUR) return `${Math.floor(past / MINUTE)}m`;
  if (past < DAY) return `${Math.floor(past / HOUR)}h`;
  if (past < 7 * DAY) return `${Math.floor(past / DAY)}d`;
  return new Date(then).toLocaleDateString("en", { month: "short", day: "numeric" });
}

const time = (at: number) => new Date(at).toLocaleTimeString([], { hour: "numeric", minute: "2-digit" });

/** The day `at`, which is so many `days` away. */
const day = (at: number, days: number) =>
  new Date(at).toLocaleDateString("en", days < 7 ? { weekday: "long" } : { month: "short", day: "numeric" });

/** `then` as a clock shows it, with the day unless that is today. */
export function clock(then: number, now: number) {
  const days = daysAgo(then, now);
  if (days < 1) return time(then);
  return days < 2 ? `Yesterday, ${time(then)}` : `${day(then, days)}, ${time(then)}`;
}

/** When something is that is still to come. */
export function comes(then: number, now: number) {
  const days = -daysAgo(then, now);
  if (days < 1) return `at ${time(then)}`;
  return days < 2 ? `tomorrow at ${time(then)}` : `on ${day(then, days)} at ${time(then)}`;
}

/** `past` milliseconds, in its two largest parts. */
export function lasted(past: number) {
  const seconds = Math.max(0, Math.round(past / 1000));
  const [minutes, hours] = [Math.floor(seconds / 60), Math.floor(seconds / 3600)];
  if (minutes < 1) return `${seconds}s`;
  if (hours < 1) return `${minutes}m ${seconds % 60}s`;
  return `${hours}h ${minutes % 60}m`;
}
