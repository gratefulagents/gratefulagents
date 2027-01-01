// Asking the Mac, and following what changes there.

/** How long a request may take to get going. */
const PATIENCE = 10_000;
/** How long one that is followed may be silent: it says something every 10 s.
    One that a phone took up again after a while had better be asked anew. */
const SILENCE = 25_000;
const STALE = 12_000;
/** By how much the two clocks may differ before that counts. */
const APART = 5_000;

export const AWAY = "Can’t reach your Mac. It may be asleep, or Tailscale may be off there or on this device.";
const SHUT =
  "Your Mac is there, but gratefulagents isn’t answering. Open it on the Mac, and check that Remote is on in its settings.";

/** What went wrong: the Mac is "away", its app is "shut", this device is let
    in "no" more, or it "said" what is wrong itself. */
export class Trouble extends Error {
  kind: "away" | "shut" | "no" | "said";

  constructor(kind: Trouble["kind"], message: string) {
    super(message);
    this.kind = kind;
  }
}

/** What to tell the user of `error`. */
export const told = (error: unknown) => (error instanceof Error ? error.message : String(error));

export const isAway = (error: unknown) => error instanceof Trouble && error.kind === "away";
/** Whether the Mac said it. The list says when that cannot be reached. */
export const isSaid = (error: unknown) => error instanceof Trouble && error.kind === "said";

/** How far this device's clock is ahead of the Mac's. */
let ahead = 0;
/** What time it is on the Mac, which is where all times come from. */
export const now = () => Date.now() - ahead;

type Options = RequestInit & { patience?: number };

async function ask(path: string, { patience = PATIENCE, ...options }: Options = {}, request = new AbortController()) {
  const slow = setTimeout(() => request.abort(), patience);
  try {
    const response = await fetch(path, { ...options, signal: request.signal });
    const apart = Date.now() - Date.parse(response.headers.get("date") ?? "");
    ahead = Math.abs(apart) > APART ? apart : 0;
    if (response.ok) return response;
    // Without words of its own it is not from the app, but from Tailscale,
    // which found nobody to pass it on to.
    const said = (await response.json().catch(() => null)) as { message?: string } | null;
    if (!said?.message) throw new Trouble("shut", SHUT);
    throw new Trouble(response.status === 401 ? "no" : "said", said.message);
  } catch (error) {
    throw error instanceof Trouble ? error : new Trouble("away", AWAY);
  } finally {
    clearTimeout(slow);
  }
}

export const get = async <T>(path: string, patience?: number): Promise<T> =>
  (await ask(path, { patience })).json() as Promise<T>;

export const tell = async <T = unknown>(path: string, what: object = {}, patience?: number): Promise<T> =>
  (await ask(path, { method: "POST", body: JSON.stringify(what), patience })).json() as Promise<T>;

export type Following = {
  /** Ask for all of it anew. */
  again: () => void;
  stop: () => void;
  /** Look whether it is still there, as after the phone was locked. */
  check: () => void;
};

/** Give `take` each thing that comes from `path()`, and ask anew whenever that
    ends. `trouble` hears what is in the way, and null once nothing is. */
export function follow<T>(
  path: () => string,
  take: (one: T) => void,
  trouble: (trouble: Trouble | null) => void = () => {},
): Following {
  let stopped = false;
  /** Whether it is to ask at once, as what it did is over by our own doing. */
  let anew = false;
  let heard = 0;
  let request = new AbortController();
  let wake: (() => void) | null = null;

  async function once() {
    request = new AbortController();
    heard = Date.now();
    const response = await ask(path(), {}, request);
    trouble(null);
    if (!response.body) return;
    const reader = response.body.pipeThrough(new TextDecoderStream()).getReader();
    for (let rest = ""; ; ) {
      const { value, done } = await reader.read();
      if (done || stopped) return;
      heard = Date.now();
      const lines = (rest + value).split("\n");
      rest = lines.pop() ?? "";
      for (const line of lines) {
        // The blank ones only say that it is still there.
        if (line) take(JSON.parse(line) as T);
        if (stopped) return;
      }
    }
  }

  async function loop() {
    for (let failed = 0; ; ) {
      anew = false;
      try {
        await once();
        failed = 0;
      } catch (error) {
        // One that broke off is asked for once more before anything is said.
        if (!anew && !stopped) error instanceof Trouble ? trouble(error) : console.warn(error);
        failed++;
      }
      if (stopped) return;
      if (anew) continue;
      await new Promise<void>((done) => {
        wake = done;
        setTimeout(done, Math.min(250 * 2 ** failed, 5_000));
      });
      wake = null;
      if (stopped) return;
    }
  }

  function again() {
    anew = true;
    request.abort();
    wake?.();
  }

  const watch = setInterval(() => Date.now() - heard > SILENCE && again(), 5_000);
  void loop();
  return {
    again,
    stop() {
      stopped = true;
      clearInterval(watch);
      again();
    },
    check() {
      if (wake || Date.now() - heard > STALE) again();
    },
  };
}
