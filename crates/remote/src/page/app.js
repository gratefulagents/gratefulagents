// The list of runs, one run's conversation, starting a new one, notifications,
// and letting this device in. What there is to show comes ready from `rows.rs`.
// Here it only becomes elements: a reply is HTML by then, and everything else
// goes in as text.

/** How long a request may take to get going. */
const PATIENCE = 10_000;
/** How long a run may take to start, as it may need a copy of a big folder. */
const STARTING = 300_000;
/** How long one that is followed may be silent: it says something every 10 s.
    One that a phone took up again after a while had better be asked anew. */
const SILENCE = 25_000;
const STALE = 12_000;
/** How long a question is there before it can be answered, so that a tap
    meant for what was in its place does not. */
const LOOK = 700;
/** How many rows more “Show earlier” brings. */
const EARLIER = 200;

const AWAY =
  "Can’t reach your Mac. It may be asleep, or Tailscale may be off there or on this device.";
const SHUT =
  "Your Mac is there, but gratefulagents isn’t answering. Open it on the Mac, and check that Remote is on in its settings.";
const UNCLEAR =
  "It’s not clear whether this started. If it did, it opens here in a moment. If not, send it again.";
const OFFER =
  "Get a notification when a run is done, fails or needs your answer, also while this is closed.";

const build = document.querySelector('meta[name="build"]').content;
const $ = (id) => document.getElementById(id);

/** An element with `props` around `children`, leaving out those not there. */
function el(tag, props, ...children) {
  const made = Object.assign(document.createElement(tag), props);
  made.append(...children.flat().filter((child) => child != null && child !== false));
  return made;
}

function icon(name) {
  const make = (tag) => document.createElementNS("http://www.w3.org/2000/svg", tag);
  const [svg, use] = [make("svg"), make("use")];
  use.setAttribute("href", `#${name}`);
  svg.setAttribute("class", `icon ${name}`);
  svg.setAttribute("aria-hidden", "true");
  svg.append(use);
  return svg;
}

const sentence = (words) => words[0].toUpperCase() + words.slice(1);

// Asking the Mac.

/** What went wrong: the Mac is "away", its app is "shut", this device is let
    in "no" more, or it "said" what is wrong itself. */
class Trouble extends Error {
  constructor(kind, message) {
    super(message);
    this.kind = kind;
  }
}

async function ask(path, { patience = PATIENCE, ...options } = {}, request = new AbortController()) {
  const slow = setTimeout(() => request.abort(), patience);
  try {
    const response = await fetch(path, { ...options, signal: request.signal });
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

const tell = (path, what = {}, patience) =>
  ask(path, { method: "POST", body: JSON.stringify(what), patience });

/** Give `take` each thing that comes from `path()`, and ask anew whenever that
    ends. `trouble` hears what is in the way, and null once nothing is. */
function follow(path, take, trouble) {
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

// Letting this device in.

/** What the user knows this device as. An iPad says that it is a Mac. */
function device() {
  const { userAgent, maxTouchPoints } = navigator;
  const is = (what) => userAgent.includes(what);
  if (is("iPhone")) return "iPhone";
  if (is("iPad") || (is("Macintosh") && maxTouchPoints > 1)) return "iPad";
  if (is("Android")) return is("Mobile") ? "Android phone" : "Android tablet";
  return is("Macintosh") ? "Mac" : "Browser";
}

/** The code in a link to connect with, or in what was pasted for one. */
const codeIn = (link) => link.trim().match(/(?:^|#pair=)([0-9a-f]{64})$/)?.[1];

function door(title, { text = "", problem = "", connect = false, retry = false } = {}) {
  $("app").hidden = true;
  $("reach").hidden = true;
  $("door").hidden = false;
  $("door-title").textContent = title;
  if (title === "Connecting") $("door-title").prepend(icon("turning"));
  $("door-text").textContent = text;
  $("door-problem").textContent = problem;
  $("door-problem").hidden = !problem;
  $("connect").hidden = !connect;
  $("retry").hidden = !retry;
}

function locked(problem) {
  list?.stop();
  open(null);
  door(`Connect this ${device()}`, {
    text: "On your Mac, open gratefulagents and go to Settings, then Remote. Choose Connect a device, and scan the code there with this one’s camera.",
    problem,
    connect: true,
  });
}

async function connect(code) {
  door("Connecting");
  try {
    await tell("/remote/pair", { code, name: device() });
    start();
  } catch (error) {
    const used = "That link was used already, or is over 10 minutes old. Get a new one on your Mac.";
    locked(error.kind === "no" ? used : error.message);
  }
}

$("connect").addEventListener("submit", (event) => {
  event.preventDefault();
  const code = codeIn($("link").value);
  $("link").value = "";
  if (code) connect(code);
  else locked("That is not a link from Settings, Remote. Copy it there and paste it here.");
});
$("retry").addEventListener("click", () => start());

// The list.

let list;
/** A code to connect with, until it is known whether this needs one. */
let code;
const listed = new Map();

function start() {
  list?.stop();
  if ($("app").hidden) door("Connecting");
  list = follow(() => "/remote/runs", showList, (trouble) => {
    if (trouble?.kind === "no") {
      list.stop();
      const given = code;
      code = null;
      if (given) connect(given);
      else locked();
    } else if (trouble && $("app").hidden) {
      door("Not connected", { text: trouble.message, retry: true });
    } else {
      $("reach").textContent = trouble?.message ?? "";
      $("reach").hidden = !trouble;
      document.body.classList.toggle("lost", !!trouble);
      // They may have changed meanwhile, or never came.
      if (!trouble) learn("models");
      if (!trouble && shown?.id === "new") learn("folders");
      if (!trouble) checkBell();
    }
  });
}

function showList({ place, page, runs }) {
  code = null;
  if (page !== build && renew(page)) return;
  if ($("app").hidden) {
    $("door").hidden = true;
    $("app").hidden = false;
    // Only now can the run be opened that the address names.
    go();
  }
  $("place").textContent = place;
  $("none").hidden = runs.length > 0;
  // What needs the user comes first.
  runs = [...runs.filter((run) => run.asks), ...runs.filter((run) => !run.asks)];
  const before = new Map(listed);
  listed.clear();
  for (const run of runs) {
    const said = JSON.stringify(run);
    const known = before.get(run.id);
    listed.set(run.id, known?.said === said ? known : { said, node: item(run) });
  }
  const nodes = [...listed.values()].map(({ node }) => node);
  if (nodes.length !== $("list").children.length || nodes.some((node, at) => node !== $("list").children[at])) {
    $("list").replaceChildren(...nodes);
  }
  const asking = runs.filter((run) => run.asks).length;
  document.title = asking ? `(${asking}) gratefulagents` : "gratefulagents";
  mark();
  if (listed.has(draft.id)) started(draft.id);
}

/** The app was updated: load its page, unless something is being written. */
function renew(page) {
  if ($("text").value.trim() || sessionStorage.getItem("renewed") === page) return false;
  sessionStorage.setItem("renewed", page);
  location.reload();
  return true;
}

function item({ id, title, project, status, asks, words, updated_at }) {
  const sign = () => {
    if (asks) return icon("needs");
    if (status === "running") return icon("turning");
    if (status === "failed") return icon("failed");
    return ["interrupted", "limit"].includes(status) && icon("interrupted");
  };
  const when = el("time", { className: "ago" }, ago(updated_at));
  when.dataset.at = updated_at;
  const link = el(
    "a",
    { className: "listed", href: `#/${id}` },
    el("span", { className: "sign" }, sign()),
    el("span", { className: "name" }, title),
    when,
    el("span", { className: "about" }, about({ project, asks, words })),
  );
  leads(link);
  return el("li", {}, link);
}

/** Have `link` open what it is to, from where the list is one step back. */
function leads(link) {
  link.addEventListener("click", (event) => {
    if (event.metaKey || event.ctrlKey) return;
    event.preventDefault();
    history.pushState({ listed: true }, "", link.href);
    go();
  });
}
leads($("begin"));

/** Where a run is, if it has a folder, and how it is. */
const about = ({ project, asks, words }) =>
  asks
    ? [el("b", {}, sentence(words)), project && ` in ${project}`]
    : [[project || "No folder", words].filter(Boolean).join(", ")];

/** How long ago `then` was, in a few letters. */
function ago(then) {
  const minutes = Math.max(0, Math.floor((Date.now() - then) / 60_000));
  if (minutes < 1) return "now";
  if (minutes < 60) return `${minutes}m`;
  if (minutes < 1440) return `${Math.floor(minutes / 60)}h`;
  if (minutes < 10_080) return `${Math.floor(minutes / 1440)}d`;
  return `${Math.floor(minutes / 10_080)}w`;
}

setInterval(() => {
  for (const when of $("list").querySelectorAll("time")) when.textContent = ago(+when.dataset.at);
}, 30_000);

/** Say in the list what is open. */
function mark() {
  for (const link of $("runs").querySelectorAll("a")) {
    if (link.hash === `#/${shown?.id}`) link.setAttribute("aria-current", "page");
    else link.removeAttribute("aria-current");
  }
}

// One run, or a new one.

let shown = null;

/** Open the run `id`, a "new" one, or none. */
function open(id) {
  $("page").close();
  if (id === (shown?.id ?? null)) return;
  shown?.stop();
  clear();
  if (id === "new") shown = begin();
  else shown = id ? converse(id) : null;
  document.body.classList.toggle("reading", !!id);
  document.body.classList.toggle("listing", !id);
  $("chosen").hidden = !id;
  $("unchosen").hidden = !!id;
  shown?.offer();
  grow();
  toEnd();
  mark();
  if (id) seen(id);
  // For who has the page read out: this is another screen.
  if (id === "new" && hasKeys()) $("text").focus();
  else if (id) $("title").focus({ preventScroll: true });
}

/** Leave nothing of what was open. */
function clear() {
  $("title").textContent = $("about").textContent = "";
  $("about").hidden = false;
  $("rows").replaceChildren();
  $("writing").replaceChildren();
  $("waiting").replaceChildren();
  $("writing").hidden = $("thinking").hidden = $("stop").hidden = $("earlier").hidden = true;
  $("fresh").hidden = $("compose").hidden = true;
  $("text").value = "";
  $("news").textContent = "";
  problem("");
  note("");
  for (const pick of picks()) offer(pick.name, []);
}

const talk = $("talk");
/** Whether what comes next is to be in view. */
let atEnd = true;
/** How far from the end still counts as there: the space below the last row. */
const NEAR = 24;

function toEnd() {
  talk.scrollTop = talk.scrollHeight;
  atEnd = true;
  $("latest").hidden = true;
}

talk.addEventListener("scroll", () => {
  atEnd = talk.scrollHeight - talk.scrollTop - talk.clientHeight < NEAR;
  $("latest").hidden = atEnd;
});
$("latest").addEventListener("click", toEnd);
// Images come later, and the keyboard takes room.
const resized = new ResizeObserver(() => atEnd && toEnd());
resized.observe(talk);
resized.observe(talk.firstElementChild);

/** The conversation of the run `id`, kept up to date. */
function converse(id) {
  const base = `/remote/runs/${id}`;
  const kept = `draft ${id}`;
  /** The number of the first row here, and each from there on. It is null
      until there are any, and `wanted` one from before that. */
  let first = null;
  let wanted = null;
  const rows = [];
  /** The calls that are open, by their ids. */
  const opened = new Set();
  let run = null;

  $("text").placeholder = "Send a message";
  $("text").ariaLabel = "Message";
  $("text").value = localStorage.getItem(kept) ?? "";

  function take(change) {
    const stay = atEnd;
    // A question says where the run is.
    if (change.run) takeRun(change.run);
    const asked = change.rows && takeRows(change.rows);
    if (change.live) takeWriting(change.live);
    if (change.waiting) {
      const texts = change.waiting.map((text) => el("li", {}, icon("next"), el("span", {}, `Up next: ${text}`)));
      $("waiting").replaceChildren(...texts);
    }
    const writes = $("writing").childElementCount > 0;
    $("writing").hidden = !writes;
    const works = run?.status === "running" && !run.asks;
    $("thinking").hidden = !works || writes || !!$("rows").querySelector(".call .turning");
    if (stay) toEnd();
    // One too long to fit is read from its start, not from its buttons.
    const above = asked ? asked.getBoundingClientRect().top - talk.getBoundingClientRect().top - 12 : 0;
    if (stay && above < -NEAR) {
      talk.scrollTop += above;
      atEnd = false;
      $("latest").hidden = false;
    }
  }

  /** Take in a tail of rows. Returns a question among those that are new. */
  function takeRows({ at, now }) {
    first ??= at;
    wanted = null;
    const height = talk.scrollHeight - talk.scrollTop;
    const more = first - at;
    if (more > 0) {
      rows.unshift(...Array(more));
      first = at;
    }
    for (const row of rows.splice(at - first + now.length)) row?.node.remove();
    let question = null;
    let after = null;
    for (let index = now.length - 1; index >= 0; index--) {
      const number = at - first + index;
      const said = JSON.stringify(now[index]);
      const before = rows[number];
      if (before?.said !== said) {
        const node = draw(now[index]);
        if (before) before.node.replaceWith(node);
        else $("rows").insertBefore(node, after);
        rows[number] = { said, node };
        if (now[index].is === "asked") question = node;
      }
      after = rows[number].node;
    }
    $("earlier").hidden = first === 0;
    // What was in view stays there as more comes above it.
    if (more > 0 && !atEnd) talk.scrollTop = talk.scrollHeight - height;
    return question;
  }

  function takeWriting({ at, now }) {
    const writing = $("writing");
    while (writing.childElementCount > at) writing.lastElementChild.remove();
    writing.append(...now.map((html) => prose(html)));
  }

  function takeRun(now) {
    if (now.asks && !run?.asks) $("news").textContent = "This run needs your answer.";
    else if (run?.status === "running" && now.status === "done") $("news").textContent = "Done.";
    run = now;
    $("title").textContent = run.title;
    $("about").replaceChildren(...about(run));
    const works = ["running", "asking"].includes(run.status);
    $("stop").hidden = !works;
    if (!works) {
      $("stop").disabled = false;
      note("");
    }
    // One that moved goes on elsewhere.
    $("compose").hidden = run.status === "moved";
    offerThinking();
    grow();
  }

  const offerThinking = () => run && offerModels(run.model, run.effort);

  /** Change what it thinks with, from its next turn on. */
  async function choose(what, value) {
    const before = run;
    run = { ...run, [what]: value };
    offerThinking();
    problem("");
    try {
      await tell(`${base}/model`, { [what]: value });
      if (shown?.id !== id) return;
      if (run.status === "asking") note("The change applies once you answer.");
      else if (run.status === "running") note("The change applies after what the run is doing now.");
    } catch (error) {
      if (shown?.id !== id) return;
      run = { ...run, [what]: before[what] };
      offerThinking();
      problem(error.message);
    }
  }

  async function send(words) {
    try {
      await tell(`${base}/messages`, { text: words });
    } catch (error) {
      if (error.kind !== "away") throw error;
      throw new Error("That may not have arrived. If it isn’t above in a moment, send it again.");
    }
    localStorage.removeItem(kept);
  }

  function draw(row) {
    switch (row.is) {
      case "said":
        return said(row);
      case "reply":
        return prose(row.html, "reply");
      case "call":
        return call(row);
      case "calls":
        return calls(row);
      case "asked":
        return asked(row);
      default:
        return el("p", { className: row.failed ? "note failed" : "note" }, row.text);
    }
  }

  function said({ text, images }) {
    const words = el("p", {}, text);
    const node = el("div", { className: "said" }, text && words, pictures(images));
    // The start is enough when it is long.
    if (text.length > 900 || text.split("\n").length > 13) {
      words.className = "long";
      const all = el("button", { type: "button" }, "Show all");
      all.addEventListener("click", () => {
        all.textContent = words.classList.toggle("long") ? "Show all" : "Show less";
      });
      node.append(all);
    }
    return node;
  }

  function pictures(images) {
    const small = images.map(({ id: image, width, height }, at) => {
      const name = images.length > 1 ? `Image ${at + 1} of ${images.length}` : "Image";
      const src = `${base}/images/${image}`;
      const node = el("button", { type: "button" }, el("img", { src, alt: name, width, height, loading: "lazy" }));
      node.addEventListener("click", () => {
        Object.assign($("picture").firstElementChild, { src, alt: name });
        $("picture").showModal();
      });
      return node;
    });
    return small.length > 0 && el("div", { className: "pictures" }, small);
  }

  /** `node`, which opens to show what `fill` puts in it, and stays open as it
      is drawn anew. */
  function opens(node, key, fill) {
    const inside = el("div", { className: "inside" });
    node.append(inside);
    node.addEventListener("toggle", () => {
      if (!node.open) return void opened.delete(key);
      opened.add(key);
      if (!inside.childElementCount) fill(inside);
    });
    node.open = opened.has(key);
    return node;
  }

  function call({ id: key, state, verb, what, code, note, refused, now, opens: more, shows, images }) {
    if (shows) return showed(key, what);
    const sign = () => {
      if (state === "now") return icon("turning");
      if (["next", "failed", "refused", "interrupted"].includes(state)) return icon(state);
      return more ? icon("more") : el("span", { className: "icon" });
    };
    const line = [
      sign(),
      el("span", { className: "verb" }, verb),
      el(code ? "code" : "span", { className: "what" }, what),
      note && el("span", { className: state === "failed" ? "bad" : "" }, note),
    ];
    const rest = [
      now && el("p", { className: "now" }, now),
      refused && el("p", { className: "why" }, refused),
      pictures(images),
    ];
    if (!more) return el("div", { className: "call" }, el("div", { className: "line" }, line), rest);
    const node = el("details", { className: "call" }, el("summary", {}, line));
    opens(node, key, (inside) => look(inside, key));
    return rest.some(Boolean) ? el("div", {}, node, el("div", { className: "call" }, rest)) : node;
  }

  /** The page `what` that the call `key` showed, to be opened. */
  function showed(key, what) {
    const name = el("span", { className: "what" }, what);
    const node = el("button", { type: "button", className: "showed" }, icon("window"), name, "Open");
    node.addEventListener("click", () => openPage(what, `${base}/pages/${key}`));
    return node;
  }

  function calls({ id: key, did, failed, calls: all, before }) {
    const line = [icon("more"), el("span", { className: "what" }, did), failed > 0 && el("span", { className: "bad" }, `${failed} failed`)];
    const node = el("details", { className: "call calls" }, el("summary", {}, line));
    return opens(node, key, (inside) => {
      const earlier = before > 0 && el("p", { className: "note" }, `${before} earlier steps are in the app on your Mac.`);
      inside.append(...[earlier, ...all.map(call)].filter(Boolean));
    });
  }

  /** Show in `inside` all there is to see of the call `key`. */
  async function look(inside, key) {
    try {
      const response = await ask(`${base}/calls/${key}`);
      const { detail, patch, page, said, output, from_end, report } = await response.json();
      const link = page && el("a", { href: page, target: "_blank", rel: "noopener noreferrer" }, "Open the page");
      const out = output && text(output);
      const parts = [
        detail && (patch ? changes(detail) : text(detail)),
        link,
        said && el("p", {}, said),
        out,
        report && prose(report, "reply"),
      ];
      inside.replaceChildren(...parts.filter(Boolean));
      if (!inside.childElementCount) inside.append(el("p", {}, "It has nothing more to show."));
      if (out && from_end) out.scrollTop = out.scrollHeight;
    } catch (error) {
      inside.replaceChildren(el("p", { className: "problem" }, error.message));
    }
  }

  function asked({ event, asks, agent, warning, here, scope, patch, only }) {
    const where = patch ? `These files, for a run in ${run.folder}:` : `In ${run.folder}:`;
    const wrong = el("p", { className: "problem", hidden: true });
    wrong.setAttribute("role", "alert");
    const button = (label, yes) => {
      const made = el("button", { type: "button", disabled: true, className: yes ? "main" : "" }, label);
      made.addEventListener("click", () => answer(yes));
      return made;
    };
    const buttons = [button("Don’t allow", false), !only && button("Allow once", true)].filter(Boolean);
    const enable = (on) => buttons.forEach((made) => (made.disabled = !on));
    setTimeout(() => enable(true), LOOK);
    async function answer(yes) {
      enable(false);
      wrong.hidden = true;
      try {
        // The question goes away once the run has gone on.
        await tell(`${base}/answer`, { event, yes });
      } catch (error) {
        wrong.textContent = error.kind === "away" ? `${AWAY} If this is still here in a moment, answer again.` : error.message;
        wrong.hidden = false;
        enable(true);
      }
    }
    return el(
      "section",
      { className: "asked" },
      el("h3", {}, icon("needs"), asks),
      here && el("p", { className: "about" }, where),
      text(scope),
      patch && changes(patch),
      agent && el("div", { className: "agent" }, el("span", {}, "The agent says"), agent),
      warning && el("p", { className: "warning" }, warning),
      only && el("p", { className: "warning" }, only),
      el("div", { className: "answers" }, buttons),
      wrong,
    );
  }

  const all = follow(
    () => (first === null ? base : `${base}?from=${wanted ?? first}`),
    take,
    (trouble) => {
      if (trouble?.kind === "no") return list?.again();
      // Such as that it was deleted. The list says what else is wrong.
      if (trouble?.kind === "said") {
        rows.length = 0;
        first = null;
        $("rows").replaceChildren(el("p", { className: "note" }, trouble.message));
        $("compose").hidden = $("stop").hidden = true;
      }
    },
  );
  $("earlier").onclick = () => {
    wanted = Math.max(0, first - EARLIER);
    all.again();
  };

  return {
    id,
    base,
    stop: all.stop,
    check: all.check,
    offer: offerThinking,
    choose,
    keep: (words) => (words ? localStorage.setItem(kept, words) : localStorage.removeItem(kept)),
    ready: () => true,
    send,
  };
}

/** Text in a box of its own, exactly as it is. */
const text = (what) => el("pre", { className: "text", tabIndex: 0 }, what);

/** A patch, with the lines it adds and removes told apart. */
function changes(patch) {
  const kind = (line) => {
    if (line.startsWith("*** ")) return "file";
    return { "+": "added", "-": "removed" }[line[0]] ?? "";
  };
  const lines = patch.split("\n").map((line) => el("span", { className: kind(line) }, line || " "));
  return el("pre", { className: "text", tabIndex: 0 }, lines);
}

/** What an agent wrote, made into HTML by `rows.rs`. Its links open beside
    this, and those that lead nowhere on the web are only their words. */
function prose(html, className = "") {
  const node = el("div", { className, innerHTML: html });
  for (const link of node.querySelectorAll("a")) {
    if (/^(https?|mailto):/i.test(link.getAttribute("href"))) {
      Object.assign(link, { target: "_blank", rel: "noopener noreferrer" });
    } else {
      link.replaceWith(...link.childNodes);
    }
  }
  for (const table of node.querySelectorAll("table")) {
    const wide = el("div", { className: "wide" });
    table.replaceWith(wide);
    wide.append(table);
  }
  return node;
}

$("picture").addEventListener("click", () => $("picture").close());

/** Show a page an agent made, which the Mac cuts off from this one too. It is a
    step of its own to go back from, as phones have a gesture for that. */
function openPage(title, src) {
  $("page-title").textContent = title;
  $("page").append(el("iframe", { title, sandbox: "allow-scripts allow-forms", src }));
  $("page").showModal();
  history.pushState({ ...history.state, page: true }, "");
}

$("close").addEventListener("click", () => $("page").close());
$("page").addEventListener("close", () => {
  $("page").querySelector("iframe").remove();
  go();
});

// A new run.

/** What the user wrote and chose for it so far. It has an `id` once it was
    sent, until something changes: the same one again makes no second run. */
let draft = JSON.parse(localStorage.getItem("new") ?? "{}");

function keep(now) {
  draft = now;
  localStorage.setItem("new", JSON.stringify(draft));
}

/** An id that sorts by when it was made, as those made on the Mac do. */
function newId() {
  const now = Date.now().toString(16).padStart(12, "0");
  return `${now.slice(0, 8)}-${now.slice(8)}-7${crypto.randomUUID().slice(15)}`;
}

/** The run `id` is there: go on to it, and forget what was written for it. What
    it thinks with stays chosen for the next one, as in the app. */
function started(id) {
  if (draft.id !== id) return;
  keep({ model: draft.model, effort: draft.effort });
  sending.delete("new");
  if (shown?.id !== "new") return;
  history.replaceState(history.state, "", `#/${id}`);
  go();
}

/** The box a new run is written in, with what it will work on and with. */
function begin() {
  const change = (what) => keep({ ...draft, ...what, id: undefined, problem: undefined });

  /** What the user chose, as far as it is there, and else what the Mac has for
      new runs. */
  function plan() {
    const { folders = [] } = known.folders ?? {};
    const { models = [], model, effort } = known.models ?? {};
    const folder = folders.find(({ path }) => (path ?? "") === draft.folder) ?? folders[0];
    return {
      folder,
      copy: !!folder?.copies && (draft.copy ?? folder.copy),
      model: models.find(({ id }) => id === draft.model)?.id ?? model,
      effort: draft.effort ?? effort,
    };
  }

  function where({ folder, copy }) {
    const problem = known.models?.problem ?? known.folders?.problem;
    if (problem) return problem;
    if (!folder) return "";
    const { path, copies, busy } = folder;
    if (!path) return "It works in an empty folder of its own, which is deleted with the run.";
    if (copy) return `It works in a separate copy of ${path} as it is now. Your files there stay as they are.`;
    const shared =
      " Another run is at work in this folder. In a separate copy, this one would not get in its way.";
    return `It works in ${path} itself.${busy && copies ? shared : ""}`;
  }

  function offerAll() {
    const now = plan();
    const { folder, copy, model, effort } = now;
    const starts = sending.has("new");
    const { folders = [] } = known.folders ?? {};
    const places = folders.map(({ name, path }) => ({ id: path ?? "", name, path }));
    offer("folder", places, folder?.path ?? "");
    const ways = [{ id: "copy", name: "In a copy" }, { id: "folder", name: "In the folder" }];
    offer("copy", folder?.copies ? ways : [], copy ? "copy" : "folder");
    offerModels(model, effort);
    for (const pick of picks()) pick.disabled = starts;
    const starting = copy ? `Making a copy of ${folder?.name}…` : "Starting…";
    $("task").textContent = starts ? starting : "What should get done?";
    if (starts) $("task").prepend(icon("turning"));
    $("where").textContent = where(now);
  }

  async function send(text) {
    const { folder, ...others } = plan();
    const id = draft.id ?? newId();
    // For when this page is gone before the answer comes.
    keep({ ...draft, id, problem: UNCLEAR });
    try {
      await tell("/remote/runs", { ...others, id, folder: folder.path, text }, STARTING);
    } catch (error) {
      // The list said by now that it is there.
      if (draft.id !== id) return;
      if (error.kind !== "away") keep({ ...draft, problem: error.message });
      throw new Error(draft.problem);
    }
    started(id);
  }

  $("title").textContent = "New run";
  $("about").hidden = true;
  $("fresh").hidden = $("compose").hidden = false;
  $("text").placeholder = "Describe a task";
  $("text").ariaLabel = "Task";
  $("text").value = draft.text ?? "";
  if (!sending.has("new")) problem(draft.problem);
  learnAll();
  return {
    id: "new",
    stop() {},
    check: learnAll,
    offer: offerAll,
    choose(what, value) {
      if (what === "folder") change({ folder: value, copy: undefined });
      else change({ [what]: what === "copy" ? value === "copy" : value });
      problem("");
      offerAll();
    },
    keep: (text) => change({ text }),
    ready: () => !!known.models?.model && !!plan().folder,
    send,
  };
}

// Choosing where and with what a run works.

/** The models, and the folders a new run can start in, as last told, or the
    `problem` with them. */
const known = {};

async function learn(what) {
  try {
    const response = await ask(`/remote/${what}`);
    known[what] = await response.json();
  } catch (error) {
    // The list says when the Mac cannot be reached.
    if (error.kind !== "said") return;
    known[what] = { problem: error.message };
  }
  shown?.offer();
  grow();
}

function learnAll() {
  learn("models");
  learn("folders");
}

const picks = () => [...$("picks").querySelectorAll("select")];

/** Let the user choose one of `options` in the pick `name`, where it is `now`.
    It is gone if there are none. */
function offer(name, options, now = "") {
  const pick = $("compose").elements[name];
  pick.parentElement.hidden = !options.length;
  pick.disabled = false;
  const said = JSON.stringify([options, now]);
  // One that is open would close.
  if (pick.said === said && pick.value === now) return;
  pick.said = said;
  pick.replaceChildren();
  for (const { id, name, path, from } of options) {
    const option = el("option", { value: id }, path ?? name);
    let group = pick.lastElementChild;
    if (from && group?.label !== from) pick.append((group = el("optgroup", { label: from })));
    (from ? group : pick).append(option);
  }
  pick.value = now;
  const chosen = options.find(({ id }) => id === now);
  pick.parentElement.querySelector("span").textContent = chosen?.name ?? "";
}

/** Offer the models, where it is the one with this `id`, and the levels that
    one has, where `effort` was chosen last. */
function offerModels(id, effort) {
  const { models = [] } = known.models ?? {};
  // It may be on no list, and there may be none yet.
  const model = models.find((model) => model.id === id) ?? { id, name: id, levels: [] };
  const all = models.includes(model) ? models : [model, ...models];
  offer("model", id ? all : [], id);
  const { levels, own, usual } = model;
  const has = (wanted) => levels.find((level) => level.id === wanted);
  const level = has(effort) ?? has(effort ? own : usual) ?? { id: "", name: "Default" };
  offer("effort", level.id || !levels.length ? levels : [level, ...levels], level.id);
}

$("compose").addEventListener("change", ({ target }) => {
  if (target.name) shown?.choose(target.name, target.value);
});

// Writing to a run, or for a new one.

/** The ids of the runs that something is on its way to: "new" if one starts. */
const sending = new Set();

function problem(message) {
  $("problem").textContent = message ?? "";
  $("problem").hidden = !message;
}

function note(message) {
  $("note").textContent = message;
  $("note").hidden = !message;
}

/** Make room for what is written, and let it be sent if it can. */
function grow() {
  const box = $("text");
  box.style.height = "auto";
  box.style.height = `${box.scrollHeight}px`;
  box.readOnly = sending.has(shown?.id);
  $("send").disabled = box.readOnly || !box.value.trim() || !shown?.ready();
}

$("text").addEventListener("input", () => {
  problem("");
  shown?.keep($("text").value);
  grow();
});
addEventListener("resize", grow);

/** Whether there is a keyboard, rather than one on the screen. */
const hasKeys = () => matchMedia("(hover: hover) and (pointer: fine)").matches;

$("text").addEventListener("keydown", (event) => {
  // On a phone, Return starts a new line. The button is right there.
  const sends = (hasKeys() && !event.shiftKey) || event.metaKey || event.ctrlKey;
  if (event.key === "Enter" && !event.isComposing && sends) {
    event.preventDefault();
    $("compose").requestSubmit();
  }
});

$("compose").addEventListener("submit", async (event) => {
  event.preventDefault();
  if ($("send").disabled) return;
  const to = shown;
  sending.add(to.id);
  problem("");
  to.offer();
  grow();
  try {
    await to.send($("text").value.trim());
    // The user may be somewhere else by now, or back.
    if (shown?.id === to.id) {
      $("text").value = "";
      toEnd();
    }
  } catch (error) {
    if (shown?.id === to.id) problem(error.message);
  } finally {
    sending.delete(to.id);
    shown?.offer();
    grow();
  }
});

$("stop").addEventListener("click", async () => {
  $("stop").disabled = true;
  try {
    await tell(`${shown.base}/stop`);
  } catch (error) {
    $("stop").disabled = false;
    problem(error.message);
  }
});

// Notifications. An iPhone or iPad has them once this is on its Home Screen.

/** What takes them, also while this is closed. */
let worker;
/** What it takes: only what it shows, and only from the Mac with this key. */
let terms;

/** Where the Mac can notify this device, which is the same each time. */
async function subscribe() {
  const { pushManager } = worker;
  try {
    return await pushManager.subscribe(terms);
  } catch (error) {
    // There is one for another key, as from before the Mac was set up anew.
    if (error.name !== "InvalidStateError") throw error;
    await (await pushManager.getSubscription())?.unsubscribe();
    return pushManager.subscribe(terms);
  }
}

/** Tell the Mac where to send them. At `first` it sends one right away. */
const notifyAt = (to, first = false) =>
  tell("/remote/push", { to: { ...to.toJSON(), page: location.origin }, first }, 30_000);

/** Find out whether they are on here. The Mac is told so again, as it may have
    forgotten. */
async function checkBell() {
  if (!worker?.pushManager) return;
  try {
    const { key } = await (await ask("/remote/push")).json();
    terms = { userVisibleOnly: true, applicationServerKey: key };
    const may = await worker.pushManager.permissionState(terms);
    const on = may === "granted" && (await worker.pushManager.getSubscription());
    showBell(!!on);
    if (on) await notifyAt(await subscribe());
    if (may === "prompt" && !localStorage.getItem("offered")) hint(OFFER, true);
  } catch {
    // The list says when the Mac cannot be reached.
  }
}

function showBell(on) {
  $("bell").hidden = false;
  $("bell").ariaPressed = on;
  $("bell").querySelector("use").setAttribute("href", on ? "#rings" : "#silent");
}

/** Say something about them, or `offer` them, or nothing any more. */
function hint(text = "", offer = false) {
  $("hint").hidden = !text;
  $("hint-text").textContent = text;
  $("turn-on").hidden = !offer;
  $("dismiss").textContent = offer ? "Not now" : "OK";
}

async function turnOn() {
  let now;
  try {
    // The phone asks the user, if they never said.
    now = await subscribe();
    await notifyAt(now, true);
    showBell(true);
    hint();
  } catch (error) {
    await now?.unsubscribe();
    const may = await worker.pushManager.permissionState(terms);
    if (may === "denied") hint(blocked());
    else if (may === "granted") hint(`Notifications could not be turned on. ${error.message}`);
  }
}

const blocked = () =>
  navigator.standalone
    ? `This ${device()} does not allow notifications from here. To change that, open its Settings, then Notifications, then gratefulagents.`
    : "This browser does not allow notifications from here. To change that, open its settings for this page.";

async function turnOff() {
  showBell(false);
  const now = await worker.pushManager.getSubscription();
  await now?.unsubscribe();
  // If this does not get there, it finds out as it sends the next one.
  await tell("/remote/push", { to: null }).catch(() => {});
}

for (const button of [$("bell"), $("turn-on")]) {
  button.addEventListener("click", async () => {
    $("bell").disabled = $("turn-on").disabled = true;
    try {
      await ($("bell").ariaPressed === "true" ? turnOff() : turnOn());
    } finally {
      $("bell").disabled = $("turn-on").disabled = false;
    }
  });
}
$("dismiss").addEventListener("click", () => {
  if (!$("turn-on").hidden) localStorage.setItem("offered", "yes");
  hint();
});

/** Open the run that one was about. */
function visit(id) {
  if (!id) return;
  if (shown) history.replaceState({ ...history.state, page: false }, "", `#/${id}`);
  else history.pushState({ listed: true }, "", `#/${id}`);
  go();
}

navigator.serviceWorker?.addEventListener("message", ({ data }) => visit(data.open));

/** The user sees the run `id`, so what was said of it can go. */
async function seen(id) {
  if (!worker) return;
  for (const one of await worker.getNotifications({ tag: id })) one.close();
  await (await caches.open("news")).delete(`/${id}`);
}

/** The runs that `worker.js` noted one of, which is gone by now. */
async function gone() {
  const [news, there] = await Promise.all([caches.open("news"), worker.getNotifications()]);
  const notes = (await news.keys()).map(({ url }) => new URL(url).pathname);
  const old = notes.filter((note) => !there.some(({ tag }) => note === `/${tag}`));
  await Promise.all(old.map((note) => news.delete(note)));
  return old.map((note) => note.slice(1));
}

/** iOS opens the run itself if this was closed when one was tapped. Otherwise
    it only brings this back, and says nothing of it: then it is the one that is
    gone, if there is only one. One that was swiped away looks the same. */
async function back() {
  if (!worker) return;
  // One that is gone before this is out of sight does not bring it back.
  const [run, ...others] = await gone();
  if (document.visibilityState !== "visible") return;
  const sure = run && !others.length && !$("text").value.trim();
  if (navigator.standalone && sure) visit(run);
  else if (shown) seen(shown.id);
}
document.addEventListener("visibilitychange", back);

navigator.serviceWorker?.ready.then((ready) => {
  worker = ready;
  checkBell();
  // What is gone already was not tapped just now.
  gone();
});

// Getting around.

function go() {
  // The page that was open here is not any more. Where browsers can, they skip
  // the steps that were taken in it.
  if (history.state?.page && !$("page").open) (window.navigation ?? history).back();
  open(location.hash.match(/^#\/([\w-]+)$/)?.[1] ?? null);
}
addEventListener("popstate", go);

$("leave").addEventListener("click", (event) => {
  event.preventDefault();
  if (history.state?.listed) return history.back();
  history.replaceState(null, "", "#/");
  go();
});

// A phone lets go of its connections while it is locked.
const check = () => {
  if (document.visibilityState !== "visible") return;
  list?.check();
  shown?.check();
};
document.addEventListener("visibilitychange", check);
addEventListener("online", check);
addEventListener("pageshow", check);

// iOS lays its keyboard over the page and moves that up, rather than leave it
// less room.
const view = window.visualViewport;
function fit() {
  if (view.scale > 1.01) return;
  document.documentElement.style.setProperty("--height", `${view.height}px`);
  document.body.classList.toggle("typing", innerHeight - view.height > 120);
  scrollTo(0, 0);
}
view?.addEventListener("resize", fit);
view?.addEventListener("scroll", fit);

// Only iOS says whether it was opened from the Home Screen.
$("install").hidden = navigator.standalone !== false || !!localStorage.getItem("installed");
$("installed").addEventListener("click", () => {
  localStorage.setItem("installed", "yes");
  $("install").hidden = true;
});

navigator.serviceWorker?.register("/worker.js").catch(() => {});

code = codeIn(location.hash);
// Not left where it could be seen or kept.
if (location.hash.startsWith("#pair=")) history.replaceState(null, "", "#/");
document.body.classList.add("listing");
go();
start();
