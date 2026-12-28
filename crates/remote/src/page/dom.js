// Making elements, and telling times.

export const build = document.querySelector('meta[name="build"]').content;
export const $ = (id) => document.getElementById(id);

/** An element with `props` around `children`, leaving out those not there. */
export function el(tag, props, ...children) {
  const made = Object.assign(document.createElement(tag), props);
  made.append(...children.flat(3).filter((child) => child != null && child !== false));
  return made;
}

/** A button that does `act`, which hears that it was tapped. */
export function button(className, act, ...children) {
  const made = el("button", { type: "button", className }, ...children);
  made.addEventListener("click", act);
  return made;
}

const drawn = (tag, attributes, ...children) => {
  const made = document.createElementNS("http://www.w3.org/2000/svg", tag);
  for (const [name, value] of Object.entries(attributes)) made.setAttribute(name, value);
  made.append(...children);
  return made;
};

export const icon = (name) =>
  drawn("svg", { class: "icon", "data-is": name, "aria-hidden": "true" }, drawn("use", { href: `#${name}` }));

/** How the eyes of each are drawn. */
const EYES = {
  asks: "M8.9 10.2v3.6M15.1 10.2v3.6",
  works: "M8.9 10.6v2.8M15.1 10.6v2.8",
  done: "M7.4 12.9q1.5-2.2 3 0M13.6 12.9q1.5-2.2 3 0",
  rests: "M7.6 12.3h2.6M13.8 12.3h2.6",
  out: "M7.7 10.8l2.4 2.4M10.1 10.8l-2.4 2.4M13.9 10.8l2.4 2.4M16.3 10.8l-2.4 2.4",
  greets: "M8.9 10.6v2.8M15.1 10.6v2.8",
};

/** Every run is one of the crew in the logo, and its eyes tell how it is: it
    "asks", "works", is "done" with something new to read, "rests" since that
    was read, or is "out". Words beside it say the same. One that "greets" is
    of no run yet. */
export function face(mood, name = "") {
  const eyes = drawn("path", { class: "eyes", d: EYES[mood] });
  const made = drawn(
    "svg",
    { class: `face ${mood}`, viewBox: "0 0 24 24", "aria-hidden": "true" },
    drawn("rect", { x: 2.5, y: 4.5, width: 19, height: 15, rx: 6.7 }),
    eyes,
  );
  // Not all of them blink at once.
  const odd = [...name].reduce((sum, letter) => (sum * 31 + letter.charCodeAt()) % 5000, 7);
  eyes.style.animationDelay = `-${odd}ms`;
  return made;
}

/** A ring that is full once all of it is `done`. */
export function ring(done) {
  const circle = (name) => drawn("circle", { class: name, cx: 12, cy: 12, r: 8.5, pathLength: 100 });
  const part = circle("part");
  part.style.strokeDasharray = `${done * 100} 100`;
  const both = done ? [circle("all"), part] : [circle("all")];
  return drawn("svg", { class: "ring", viewBox: "0 0 24 24", "aria-hidden": "true" }, ...both);
}

/** The run's mood, by how it is. */
export function mood({ asks, status, unread }) {
  if (asks) return "asks";
  if (status === "running") return "works";
  if (["failed", "interrupted", "limit"].includes(status)) return "out";
  return unread ? "done" : "rests";
}

/** Whether it has something for the user that they have not seen to yet. */
export const isNews = (run) => !!run && (run.asks || run.unread);

/** Whether it is at work, or would be if it were answered. */
export const atWork = (run) => ["running", "asking"].includes(run?.status);

export const sentence = (words) => words[0].toUpperCase() + words.slice(1);

/** `count` of what one is called `one`. */
export const many = (count, one) => `${count.toLocaleString("en")} ${one}${count === 1 ? "" : "s"}`;

/** Text with what could hide or reorder part of it written out, as Rust's
    `visible` does it. */
export const visible = (text) =>
  text.replace(/[\p{Cc}\p{Cf}\u2028\u2029]/gu, (letter) =>
    letter === "\n" || letter === "\t" ? letter : `\\u{${letter.codePointAt().toString(16)}}`,
  );

const MINUTE = 60_000;
const HOUR = 60 * MINUTE;
const DAY = 24 * HOUR;

/** How many midnights ago `then` was. */
export function daysAgo(then, now) {
  const day = (at) => new Date(at).setHours(0, 0, 0, 0);
  return Math.round((day(now) - day(then)) / DAY);
}

/** How long before `now` `then` was, in a few letters. */
export function ago(then, now) {
  const past = now - then;
  if (past < MINUTE) return "now";
  if (past < HOUR) return `${Math.floor(past / MINUTE)}m`;
  if (past < DAY) return `${Math.floor(past / HOUR)}h`;
  if (past < 7 * DAY) return `${Math.floor(past / DAY)}d`;
  return new Date(then).toLocaleDateString("en", { month: "short", day: "numeric" });
}

/** `then` as a clock shows it, with the day unless that is today. */
export function clock(then, now) {
  const time = new Date(then).toLocaleTimeString([], { hour: "numeric", minute: "2-digit" });
  const days = daysAgo(then, now);
  if (days < 1) return time;
  if (days < 2) return `Yesterday, ${time}`;
  const far = days < 7 ? { weekday: "long" } : { month: "short", day: "numeric" };
  return `${new Date(then).toLocaleDateString("en", far)}, ${time}`;
}

/** `past` milliseconds, in its two largest parts. */
export function lasted(past) {
  const seconds = Math.max(0, Math.round(past / 1000));
  const [minutes, hours] = [Math.floor(seconds / 60), Math.floor(seconds / 3600)];
  if (minutes < 1) return `${seconds}s`;
  if (hours < 1) return `${minutes}m ${seconds % 60}s`;
  return `${hours}h ${minutes % 60}m`;
}

/** A button that copies what `text()` gives. */
export function copier(text, ...label) {
  const made = button("copies", async () => {
    try {
      await navigator.clipboard.writeText(text());
    } catch {
      return;
    }
    made.replaceChildren(icon("check"), "Copied");
    clearTimeout(made.timer);
    made.timer = setTimeout(rest, 1600);
  });
  const rest = () => made.replaceChildren(icon("copy"), ...label);
  made.ariaLabel = "Copy";
  rest();
  return made;
}

/** Whether there is a keyboard, rather than one on the screen. */
export const hasKeys = () => matchMedia("(hover: hover) and (pointer: fine)").matches;

/** Whether there is room for the list beside a run, and for its changes too. */
export const isWide = () => matchMedia("(min-width: 48rem)").matches;
export const isWidest = () => matchMedia("(min-width: 68rem)").matches;

/** What the user knows this device as. An iPad says that it is a Mac. */
export function device() {
  const { userAgent, maxTouchPoints } = navigator;
  const is = (what) => userAgent.includes(what);
  if (is("iPhone")) return "iPhone";
  if (is("iPad") || (is("Macintosh") && maxTouchPoints > 1)) return "iPad";
  if (is("Android")) return is("Mobile") ? "Android phone" : "Android tablet";
  return is("Macintosh") ? "Mac" : "browser";
}
