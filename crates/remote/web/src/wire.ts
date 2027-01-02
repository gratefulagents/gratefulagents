// What the Mac sends, as `routes.rs`, `rows.rs` and `beside.rs` write it. All
// times are in milliseconds since 1970 unless they say for how long.

export type Status = "running" | "asking" | "done" | "stopped" | "limit" | "failed" | "interrupted" | "moved";

/** A run in the list of them. */
export type Run = {
  id: string;
  title: string;
  /** The name of its folder or repository, or empty for none. */
  project: string;
  folder: string;
  status: Status;
  asks: boolean;
  unread: boolean;
  /** What it does now, or did or said last. */
  says: string | null;
  model: string;
  effort: string | null;
  updated_at: number;
  /** How it is, when it is not simply done. */
  words: string | null;
};

/** The list: with a `place` all of it, and then what changed. */
export type Listed = {
  place?: string;
  user?: string | null;
  /** Which build of the page fits the Mac's app. */
  page?: string;
  runs: Run[];
  gone: string[];
  news: News[];
};

export type News = { run: string; text: string };

export type Image = { id: string; width: number; height: number };

export type SlackMessage = { title: string; html: string };

export type Kind =
  | "run"
  | "return"
  | "end"
  | "read"
  | "see"
  | "edit"
  | "find"
  | "show"
  | "web"
  | "page"
  | "past"
  | "look"
  | "set"
  | "use"
  | "hand"
  | "tell"
  | "wait"
  | "halt"
  | "plan";

export type Call = {
  id: string;
  kind: Kind;
  state: "next" | "now" | "done" | "left" | "failed" | "refused" | "interrupted";
  verb: string;
  what: string;
  /** Whether that is code. */
  code: boolean;
  note: string | null;
  refused: string | null;
  opens: boolean;
  shows: boolean;
  slack?: SlackMessage;
  images: Image[];
};

/** What a run waits for the user to allow. */
export type Question = {
  event: number;
  asks: string;
  agent: string | null;
  reviewer: string | null;
  warning: string | null;
  here: boolean;
  about: string | null;
  scope: string;
  slack?: SlackMessage;
  patch: string | null;
  yes: string;
  only: string | null;
};

export type Row =
  | { is: "said"; text: string; images: Image[]; at: number | null }
  | { is: "task"; text: string; first: boolean }
  | { is: "reply"; html: string; text: string | null; at: number | null }
  | { is: "work"; id: string; took: number | null; did: string; failed: number; refused: number }
  | ({ is: "call" } & Call)
  | { is: "calls"; id: string; did: string; failed: number; calls: Call[]; before: number }
  | { is: "subagents"; ids: string[] }
  | ({ is: "asked" } & Question)
  | { is: "note"; text: string; failed: boolean }
  | { is: "undone" };

/** What takes the place of all there was from number `at` on. */
export type Tail<T> = { at: number; now: T[] };

export type Step = { step: string; status: "pending" | "in_progress" | "completed" };

export type How = "waiting" | "working" | "done" | "failed" | "ended";

export type Subagent = {
  id: string;
  name: string;
  how: How;
  /** What it does, or what became of it, and what it does that to. */
  told: string;
  code: string | null;
  since: number | null;
  /** For how many milliseconds it was at it. */
  took: number | null;
  steps: number;
  tokens: number;
  model: string | null;
  effort: string | null;
  /** Whether it is of the latest turn, of one before, or there no more. */
  when: "now" | "before" | "gone";
};

/** A command that was left running. */
export type Command = {
  id: string;
  name: string | null;
  /** The command in one line, and all of it. */
  line: string;
  command: string;
  how: How;
  told: string;
  since: number | null;
  took: number | null;
  /** The subagent that started it, if one did. */
  by: string | null;
  when: "now" | "before" | "gone";
};

export type Pull = { title: string; repo: string; number: number; url: string };

export type Now = { since: number | null; says: string | null };

/** What is new in a conversation. */
export type Change = {
  run?: Run;
  rows?: Tail<Row>;
  /** The blocks of the reply being written, as HTML. */
  live?: Tail<string>;
  waiting?: string[];
  plan?: Step[];
  now?: Now;
  subagents?: Subagent[];
  commands?: Command[];
  pulls?: Pull[];
};

/** All there is to see of a call. */
export type Opened = {
  detail: string | null;
  patch: boolean;
  /** The plan it set, in place of that. */
  plan: Step[] | null;
  page: string | null;
  said: string | null;
  output: string | null;
  from_end: boolean;
  /** What a subagent reported, as HTML. */
  report: string | null;
};

/** What a command printed: the text before without its first `drop` letters, up
    to `keep` of those left, and `more`. */
export type Printed = { command?: Command; seen: boolean; drop: number; keep: number; more: string };

/** What was sent, with its images as files in base64. */
export type Message = { text: string; images?: string[] };

/** Which line of a diff: in the file as it is, or as it was. */
export type Side = { is: number } | { was: number };

export type Comment = { path: string; lines: { from: Side; to: Side }; quoted: string; text: string };

export type ChangedFile = {
  path: string;
  /** Lines added and removed, unless it is no text. */
  lines: [number, number] | null;
  was: boolean;
  is: boolean;
  others: boolean;
  diff: string | null;
  /** Whether that is left out, to be asked for by itself. */
  long: boolean;
};

export type Shipping = {
  told: string;
  commit: { about: string; files: string[]; branch: string | null } | null;
  push: { about: string; branch: string; shown: string } | null;
  /** The page to open a pull request on. */
  pull: string | null;
};

export type Level = { id: string; name: string };

export type Model = {
  id: string;
  name: string;
  /** Whose it is. */
  from: string;
  levels: Level[];
  /** The level it thinks at while none is chosen, and the one it takes in place
      of one it does not have. */
  usual: string | null;
  own: string | null;
};

export type Models = { models: Model[]; model: string; effort: string | null };

export type Folder = { name: string; path: string | null; copies: boolean; copy: boolean; busy: boolean };

export type Project = {
  id: string;
  name: string;
  folders: string[];
  runs: string[];
  coordinator: string | null;
  brief: string;
  decisions: { text: string; run: string | null }[];
  /** Each with what the user calls it, if they named it. */
  pins: { to: string; name: string | null }[];
};

export type Automation = {
  id: string;
  version: number;
  name: string;
  prompt: string;
  every: string;
  folder: string | null;
  copy: boolean;
  model: string;
  effort: string | null;
  /** Null while it is paused. */
  next_at: number | null;
  /** Whether it is passed over for now, as its project is archived. */
  rests: boolean;
  problem: string | null;
  recent: { run: string; at: number; manual: boolean }[];
};

export type Undoing = { from: number; about: string };

/** How much is used of a subscription. */
export type Plan = {
  name: string;
  windows: { name: string; used: number; resets_at: number | null }[];
  reached: string | null;
  credits: string | null;
  problem: string | null;
};
