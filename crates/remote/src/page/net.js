// Asking the Mac, and following what changes there.

/** How long a request may take to get going. */
const PATIENCE = 10_000;
/** How long one that is followed may be silent: it says something every 10 s.
    One that a phone took up again after a while had better be asked anew. */
const SILENCE = 25_000;
const STALE = 12_000;
/** By how much the two clocks may differ before that counts. */
const APART = 5_000;

export const AWAY =
  "Can’t reach your Mac. It may be asleep, or Tailscale may be off there or on this device.";
const SHUT =
  "Your Mac is there, but gratefulagents isn’t answering. Open it on the Mac, and check that Remote is on in its settings.";

/** What went wrong: the Mac is "away", its app is "shut", this device is let
    in "no" more, or it "said" what is wrong itself. */
class Trouble extends Error {
  constructor(kind, message) {
    super(message);
    this.kind = kind;
  }
}

/** How far this device's clock is ahead of the Mac's. */
let ahead = 0;
/** What time it is on the Mac, which is where all times come from. */
export const now = () => Date.now() - ahead;

export async function ask(path, { patience = PATIENCE, ...options } = {}, request = new AbortController()) {
  const slow = setTimeout(() => request.abort(), patience);
  try {
    const response = await fetch(path, { ...options, signal: request.signal });
    const apart = Date.now() - Date.parse(response.headers.get("date"));
    ahead = Math.abs(apart) > APART ? apart : 0;
    if (response.ok) return response;
    // Without words of its own it is not from the app, but from Tailscale,
    // which found nobody to pass it on to.
    const said = await response.json().catch(() => null);
    if (!said?.message) throw new Trouble("shut", SHUT);
    throw new Trouble(response.status === 401 ? "no" : "said", said.message);
  } catch (error) {
    throw error instanceof Trouble ? error : new Trouble("away", AWAY);
  } finally {
    clearTimeout(slow);
  }
}

export const get = async (path, patience) => (await ask(path, { patience })).json();

export const tell = async (path, what = {}, patience) =>
  (await ask(path, { method: "POST", body: JSON.stringify(what), patience })).json();

/** Give `take` each thing that comes from `path()`, and ask anew whenever that
    ends. `trouble` hears what is in the way, and null once nothing is. */
export function follow(path, take, trouble) {
  let stopped = false;
  /** Whether it is to ask at once, as what it did is over by our own doing. */
  let anew = false;
  let heard = 0;
  let request;
  let wake = null;

  async function once() {
    request = new AbortController();
    heard = Date.now();
    const response = await ask(path(), {}, request);
    trouble(null);
    const reader = response.body.pipeThrough(new TextDecoderStream()).getReader();
    for (let rest = ""; ; ) {
      const { value, done } = await reader.read();
      if (done || stopped) return;
      heard = Date.now();
      const lines = (rest + value).split("\n");
      rest = lines.pop();
      for (const line of lines) {
        // The blank ones only say that it is still there.
        if (line) take(JSON.parse(line));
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
      await new Promise((done) => {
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
  loop();
  return {
    again,
    stop() {
      stopped = true;
      clearInterval(watch);
      again();
    },
    /** Look whether it is still there, as after the phone was locked. */
    check() {
      if (wake || Date.now() - heard > STALE) again();
    },
  };
}
