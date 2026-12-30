// One run's conversation, kept up to date. What there is to show comes ready
// from `rows.rs`: a reply is HTML by then, and all else goes in as text.

import { changesOf } from "./changes.js";
import { patched, prose, text as boxed, written } from "./code.js";
import { problem, refresh, writeAgain, writeTo } from "./compose.js";
import { $, atWork, button, clock, copier, el, face, icon, isWide, lasted, many, mood, ring } from "./dom.js";
import { runs } from "./home.js";
import { chooseModel, thinking } from "./models.js";
import { AWAY, follow, get, now, tell } from "./net.js";
import { isInView, whenThere } from "./news.js";
import { bell, isOffered, tidy, turn } from "./phone.js";
import { go, step, unstep } from "./route.js";
import { choice, sheet } from "./sheet.js";

/** How long a question is there before it can be answered, so that a tap
    meant for what was in its place does not. */
const LOOK = 700;
/** How many rows more are asked for at a time. */
const EARLIER = 120;
/** How long a message with images may take to get there. */
const SENDING = 120_000;
/** How far from the end still counts as there. */
const NEAR = 32;

const talk = $("talk");
/** Whether what comes next is to be in view, and how far down that was last. */
let atEnd = true;
let was = 0;

function toEnd() {
  talk.scrollTop = talk.scrollHeight;
  was = talk.scrollTop;
  atEnd = true;
  $("latest").hidden = true;
}

talk.addEventListener("scroll", () => {
  // That more came below is no way from the end. Going up is.
  if (talk.scrollHeight - talk.scrollTop - talk.clientHeight < NEAR) atEnd = true;
  else if (talk.scrollTop < was) atEnd = false;
  was = talk.scrollTop;
  $("latest").hidden = atEnd;
});
$("latest").addEventListener("click", () => {
  talk.scrollTo({ top: talk.scrollHeight, behavior: "smooth" });
});

// Images come later, the keyboard takes room, and what is at the bottom lies
// over the end of the conversation.
const resized = new ResizeObserver(() => {
  $("chosen").style.setProperty("--dock", `${$("dock").offsetHeight}px`);
  if (atEnd) toEnd();
});
for (const node of [talk, talk.firstElementChild, $("dock")]) resized.observe(node);

/** Where the reading starts, below what lies over the conversation. */
const top = () => talk.getBoundingClientRect().top + Number.parseFloat(getComputedStyle(talk).paddingTop);

/** Do `change` to the conversation, and leave what is in view where it is. */
function hold(change) {
  if (atEnd) {
    change();
    return toEnd();
  }
  const from = top();
  const held = [...$("rows").children].filter((row) => row.getBoundingClientRect().bottom > from);
  const were = held.map((row) => row.getBoundingClientRect().top);
  change();
  const at = held.findIndex((row) => row.isConnected);
  if (at >= 0) talk.scrollTop += held[at].getBoundingClientRect().top - were[at];
}

/** What each kind of step is drawn as. */
const SIGNS = {
  run: "terminal",
  return: "terminal",
  end: "terminal",
  read: "file",
  see: "eye",
  edit: "pencil",
  show: "window",
  web: "globe",
  page: "globe",
  past: "search",
  hand: "helper",
  tell: "helper",
  wait: "helper",
  halt: "helper",
  plan: "plan",
};

/** The conversation of the run `id`. */
export function converse(id) {
  const base = `/remote/runs/${id}`;
  const kept = `draft ${id}`;
  /** Whether it is asked for anew, so that all of it comes again. */
  let anew = true;
  /** The number of the first row here, which is null until there are any, and
      the one from which more are `wanted`. */
  let first = null;
  let wanted = null;
  /** The rows from there on, each with what it says and its node. */
  const rows = [];
  /** What the user opened, by its id. */
  const opened = new Set();
  /** How it is, at first as the list has it. */
  let run = runs.get(id) ?? null;
  let plan = [];
  let doing = {};
  let waiting = [];
  /** What is on its way, until it is heard of from the Mac. */
  let sent = "";
  /** What it asks, and the last of that the user has seen. */
  let question = null;
  let asked = null;
  /** What calls off to wait for the user. */
  let callOff = () => {};
  let closed = false;
  const works = () => run?.status === "running" && !run.asks;
  const changes = changesOf(id, () => run, () => hold(showPills));

  // Taking in what is new.

  function take(change) {
    const isFirst = first === null;
    if (anew) {
      anew = false;
      const none = { rows: { at: 0, now: [] }, live: { at: 0, now: [] }, plan: [], now: {} };
      change = { ...none, ...change };
    }
    const said = change.waiting?.length || change.rows?.now.some(({ is }) => is === "said");
    if (said) sent = "";
    hold(() => {
      if (change.run) takeRun(change.run);
      if (change.rows) takeRows(change.rows);
      if (change.live) takeWriting(change.live);
      if (change.now) doing = change.now;
      if (change.waiting) waiting = change.waiting;
      if (change.waiting || change.run || said) showWaiting();
      if (change.plan) plan = change.plan;
      showLive();
      showPills();
    });
    if (change.rows && atWork(run)) changes.soon();
    refresh();
    if (isFirst && run?.unread) toAnswer();
    look();
  }

  /** Show an answer that is new to the user from its start. */
  function toAnswer() {
    const last = rows.at(-1);
    if (last?.row.is !== "reply") return;
    const above = last.node.getBoundingClientRect().top - top();
    if (above >= 0) return;
    talk.scrollTop += above;
    atEnd = false;
    $("latest").hidden = false;
  }

  /** Once the user is there and has it before them, they have seen what is new. */
  function look() {
    const isNew = run?.unread || (run?.asks && question && question !== asked);
    if (!isNew || first === null || !isInView(id)) return;
    callOff();
    callOff = whenThere(() => {
      run = { ...run, unread: false };
      asked = question;
      // If this does not get there, it is said the next time.
      tell(`${base}/seen`).then(() => tidy(), () => {});
    });
  }

  function takeRun(is) {
    const before = run;
    run = is;
    if (is.asks && !before?.asks) $("news").textContent = "This run needs your answer.";
    else if (before?.status === "running" && is.status === "done") $("news").textContent = "Done.";
    showHead();
    // One that moved goes on elsewhere.
    $("compose").hidden = is.status === "moved";
    if (before?.status !== is.status) changes.read();
  }

  function showHead() {
    $("title").textContent = run?.title ?? "";
    $("about").textContent = run ? run.project || "No folder" : "";
    $("mood").replaceChildren(run ? face(mood({ ...run, unread: false }), id) : "");
    $("about-run").hidden = !run;
  }

  /** Put a tail of rows in place of what was there. Those that say the same
      stay as they are, also where fewer come before them now, as when a turn
      is over. */
  function takeRows({ at, now: tail }) {
    const all = first === null || at < first;
    const start = all ? 0 : at - first;
    if (all) first = at;
    const old = rows.splice(start);
    for (const row of tail) {
      const said = JSON.stringify(row);
      const known = old.findIndex((one) => one.said === said);
      rows.push(known < 0 ? { said, row, node: draw(row) } : old.splice(known, 1)[0]);
    }
    for (const { node } of old) node.remove();
    const list = $("rows");
    let next = start ? rows[start - 1].node.nextSibling : list.firstChild;
    for (const { node } of rows.slice(start)) {
      if (node === next) next = node.nextSibling;
      else list.insertBefore(node, next);
    }
    wanted = null;
    $("earlier").hidden = first === 0;
    // It says again whether the start of them is near.
    if (all) near.unobserve($("earlier")), near.observe($("earlier"));
    const last = rows.findLast(({ row }) => row.is === "asked");
    if (last?.said === question) return;
    question = last?.said;
    $("question").replaceChildren(last ? ask(last.row) : "");
  }

  /** The reply as far as it is written. Only its last blocks change. */
  function takeWriting({ at, now: blocks }) {
    const writing = $("writing");
    while (writing.childElementCount > at) writing.lastElementChild.remove();
    writing.append(...blocks.map((html) => prose(html)));
    writing.hidden = !writing.childElementCount;
  }

  // What it does now.

  function showLive() {
    $("live").hidden = !works() || first === null;
    if ($("live").hidden) return;
    if (!$("face").firstChild) $("face").append(face("works", id));
    const calls = rows.some(({ row }) => row.is === "call" && row.state === "now");
    const writes = $("writing").childElementCount > 0;
    $("doing").textContent = writes ? "Writing" : (doing.thinks ?? (calls ? "Working" : "Thinking"));
    showTook();
  }

  function showTook() {
    // While the Mac is out of reach nobody here knows.
    if ($("live").hidden || document.body.classList.contains("lost")) return;
    $("took").textContent = doing.since ? lasted(now() - doing.since) : "";
  }
  const ticks = setInterval(showTook, 1000);

  function showWaiting() {
    const bubble = (text, ...foot) =>
      el("div", { className: "said waits" }, el("div", { className: "bubble" }, written(text)), el("footer", {}, foot));
    const all = waiting.map((text, at) =>
      bubble(
        text,
        el("span", {}, works() ? "Up next" : "Not read yet"),
        button("quietly", ({ currentTarget: tapped }) => takeBack(tapped, at, text), "Take back"),
        works() && at === waiting.length - 1 && button("quietly", hurry, "Send now"),
      ),
    );
    if (sent) all.push(bubble(sent, el("span", {}, "Sending")));
    $("waiting").hidden = !all.length;
    $("waiting").replaceChildren(...all);
  }

  /** Do `act`, with what was `tapped` out of use meanwhile. */
  async function by(tapped, act) {
    tapped.disabled = true;
    problem("");
    try {
      await act();
    } catch (error) {
      tapped.disabled = false;
      if (!closed) problem(error.message);
    }
  }

  /** Have the agent read them now, rather than after what it does. */
  const hurry = ({ currentTarget: tapped }) => by(tapped, () => tell(`${base}/hurry`));

  const takeBack = (tapped, at, text) =>
    by(tapped, async () => {
      const message = await tell(`${base}/unsend`, { at, text }, SENDING);
      if (!closed) writeAgain(message);
    });

  /** What there is besides the conversation: a way to have it go on or to hear
      when it is done, its plan, and what it changed. */
  function showPills() {
    const done = plan.filter(({ status }) => status === "completed").length;
    const changed = changes.told();
    const rests = ["failed", "interrupted", "stopped"].includes(run?.status) && first !== null;
    // Beside the list, that offers it.
    const tells = works() && isOffered() && !isWide();
    const said = JSON.stringify([rests, tells, done, plan.length, changed]);
    if ($("pills").said === said) return;
    $("pills").said = said;
    const goOn = ({ currentTarget: tapped }) => by(tapped, () => send({ text: "Go on." }));
    const hear = async () => {
      await turn(true);
      if (!closed) problem(bell.why);
    };
    $("pills").replaceChildren(
      ...[
        rests && button("chip", goOn, icon("again"), "Go on"),
        tells && button("chip", hear, icon("bell"), "Tell me when it’s done"),
        plan.length && button("chip", showPlan, ring(done / plan.length), `${done} of ${plan.length} done`),
        changed && button("chip", () => go(`#/${id}/changes`), icon("file"), changes.words()),
      ].filter(Boolean),
    );
  }

  function showPlan() {
    const step = ({ step, status }) => {
      const sign = { completed: icon("check"), in_progress: icon("turning") }[status];
      const heard = { completed: "Done: ", in_progress: "Doing now: " }[status] ?? "";
      const words = el("span", {}, el("span", { className: "unseen" }, heard), step);
      return el("li", { className: status }, el("span", { className: "sign" }, sign), words);
    };
    sheet("Plan", el("ol", { className: "steps" }, plan.map(step)));
  }

  // Drawing a row.

  function draw(row) {
    switch (row.is) {
      case "said":
        return said(row);
      case "reply":
        return reply(row);
      case "work":
        return work(row);
      case "call":
        return call(row);
      case "calls":
        return calls(row);
      case "asked":
        // It is at the bottom, where the thumb is: `ask`.
        return el("div", { hidden: true });
      default: {
        const className = row.failed ? "note failed" : "note";
        return el("p", { className }, row.failed && icon("failed"), el("span", {}, row.text));
      }
    }
  }

  function said({ text, images, at }) {
    const words = text && el("div", { className: "bubble" }, written(text));
    const when = at && el("time", {}, clock(at, now()));
    const node = el("div", { className: "said" }, when, pictures(images), words);
    // The start is enough when it is long.
    if (text.length > 700 || text.split("\n").length > 11) {
      words.classList.add("long");
      const all = button("quietly", () => {
        all.textContent = words.classList.toggle("long") ? "Show all" : "Show less";
      }, "Show all");
      node.append(all);
    }
    return node;
  }

  function reply({ html, text, at }) {
    const node = prose(html, "reply");
    if (text !== null) {
      node.append(el("footer", {}, copier(() => text), at && el("time", {}, clock(at, now()))));
    }
    return node;
  }

  function pictures(images) {
    const small = images.map(({ id: image, width, height }, at) => {
      const name = images.length > 1 ? `Image ${at + 1} of ${images.length}` : "Image";
      const src = `${base}/images/${image}`;
      const look = () => {
        Object.assign($("picture").firstElementChild, { src, alt: name });
        lay($("picture"));
      };
      return button("", look, el("img", { src, alt: name, width, height, loading: "lazy" }));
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

  /** Fill `inside` with what `ask` gets, or say what went wrong. */
  async function fill(inside, ask) {
    const loading = el("p", { className: "note" }, icon("turning"), el("span", {}, "Loading"));
    const slow = setTimeout(() => inside.append(loading), 300);
    let parts;
    try {
      parts = await ask();
    } catch (error) {
      parts = [el("p", { className: "problem" }, error.message)];
    }
    clearTimeout(slow);
    inside.replaceChildren(...parts);
  }

  const failures = (failed, refused = 0) => [
    failed > 0 && el("span", { className: "bad" }, `${failed} failed`),
    refused > 0 && el("span", { className: "bad" }, `${refused} not allowed`),
  ];

  /** All it did before an answer, which few want to see again. */
  function work({ id: key, took, did, failed, refused }) {
    const worked = took === null ? "Worked" : `Worked for ${lasted(took)}`;
    const line = el(
      "summary",
      {},
      el("span", { className: "worked" }, worked, icon("more")),
      el("span", { className: "did" }, did && el("span", {}, did), failures(failed, refused)),
    );
    const node = el("details", { className: "work" }, line);
    const done = async () => (await get(`${base}/turns/${key}`)).rows.map(draw);
    return opens(node, `turn ${key}`, (inside) => fill(inside, done));
  }

  function call({ id: key, kind, state, verb, what, code, note, refused, now, opens: more, shows, images }) {
    if (shows) return showed(key, what);
    const sign = { now: "turning", next: "clock", refused: "refused", interrupted: "interrupted" }[state];
    const line = [
      icon(sign ?? SIGNS[kind] ?? "tool"),
      el("span", { className: "verb" }, verb),
      el(code ? "code" : "span", { className: "what" }, what),
      note && el("span", { className: state === "failed" ? "bad" : "" }, note),
      more && icon("more"),
    ];
    const rest = [
      now && el("p", { className: "now" }, now),
      refused && el("p", { className: "why" }, refused),
      pictures(images),
    ];
    const className = `call ${state}`;
    if (!more) return el("div", { className }, el("div", { className: "line" }, line), rest);
    const node = el("details", { className }, el("summary", {}, line));
    opens(node, key, (inside) => fill(inside, () => all(key)));
    return rest.some(Boolean) ? el("div", {}, node, el("div", { className }, rest)) : node;
  }

  /** All there is to see of the call `key`. */
  async function all(key) {
    const { detail, patch, page, said, output, from_end, report } = await get(`${base}/calls/${key}`);
    const out = output && boxed(output);
    // The end of it is what matters, once it has a height.
    if (out && from_end) requestAnimationFrame(() => (out.scrollTop = out.scrollHeight));
    const parts = [
      detail && (patch ? patched(detail) : boxed(detail)),
      page && el("a", { href: page, target: "_blank", rel: "noopener noreferrer" }, "Open the page"),
      said && el("p", {}, said),
      out,
      report && prose(report, "reply"),
    ].filter(Boolean);
    return parts.length ? parts : [el("p", {}, "It has nothing more to show.")];
  }

  function calls({ id: key, did, failed, calls: latest, before }) {
    const line = [icon("tool"), el("span", { className: "what" }, did), failures(failed), icon("more")];
    const node = el("details", { className: "call calls" }, el("summary", {}, line));
    return opens(node, key, (inside) => {
      const words = `${many(before, "earlier step")} ${before === 1 ? "is" : "are"} in the app on your Mac.`;
      const earlier = before > 0 && el("p", { className: "note" }, words);
      inside.append(...[earlier, ...latest.map(call)].filter(Boolean));
    });
  }

  /** The page `what` that the call `key` showed, to be opened. */
  function showed(key, what) {
    const look = () => openPage(what, `${base}/pages/${key}`);
    return button("showed", look, icon("window"), el("span", { className: "what" }, what), el("b", {}, "Open"));
  }

  // What it waits for the user to allow.

  function ask({ event, asks, agent, reviewer, warning, here, scope, patch, only }) {
    const wrong = el("p", { className: "problem", hidden: true, role: "alert" });
    const buttons = [
      button("", () => answer(false), "Don’t allow"),
      !only && button("main", () => answer(true), "Allow once"),
    ].filter(Boolean);
    const enable = (on) => buttons.forEach((made) => (made.disabled = !on));
    enable(false);
    setTimeout(() => enable(true), LOOK);

    async function answer(yes) {
      enable(false);
      wrong.hidden = true;
      try {
        // The question goes away once the run has gone on.
        await tell(`${base}/answer`, { event, yes });
      } catch (error) {
        const unclear = `${AWAY} If this is still here in a moment, answer again.`;
        wrong.textContent = error.kind === "away" ? unclear : error.message;
        wrong.hidden = false;
        enable(true);
      }
    }

    // Out of the way of what led to it, for as long as the user reads that.
    // What cannot be seen cannot be allowed either.
    const fold = button("round", () => {
      // The keyboard has its room, so that goes first.
      const types = document.body.classList.contains("typing");
      if (types) document.activeElement.blur();
      const folded = !types && !card.classList.contains("folded");
      card.classList.toggle("folded", folded);
      fold.ariaExpanded = !folded;
    }, icon("caret"));
    fold.ariaLabel = "What it asks";
    fold.ariaExpanded = true;
    const where = patch ? `These files, for a run in ${run.folder}:` : `In ${run.folder}:`;
    // A patch of only what is asked for says so itself.
    const names = patch?.match(/(?<=^\*\*\* (?:\w+ File|Move to): ).*$/gm) ?? [];
    const isSaid = names.length === 1 && names[0] === scope;
    const card = el(
      "section",
      { className: "asked" },
      el("header", {}, face("asks"), el("h3", {}, asks), fold),
      el(
        "div",
        { className: "inside scrolls" },
        agent && el("blockquote", {}, el("span", {}, "The agent says"), agent),
        reviewer && el("blockquote", {}, el("span", {}, "The reviewer says"), reviewer),
        here && el("p", { className: "where" }, isSaid ? `In ${run.folder}:` : where),
        !isSaid && boxed(scope),
        patch && patched(patch),
        warning && el("p", { className: "warning" }, warning),
        only && el("p", { className: "warning" }, only),
      ),
      el("div", { className: "answers" }, buttons),
      wrong,
    );
    return card;
  }

  // What the user does with it.

  /** Change what it thinks with, from its next turn on. */
  async function choose(what) {
    const { model, effort } = run;
    run = { ...run, ...what };
    refresh();
    problem("");
    try {
      await tell(`${base}/model`, what);
    } catch (error) {
      run = { ...run, model, effort };
      if (closed) return;
      refresh();
      problem(error.message);
    }
  }

  async function send(message) {
    sent = message.text || many(message.images?.length || message.comments.length, message.images?.length ? "image" : "comment");
    showWaiting();
    toEnd();
    try {
      await tell(`${base}/messages`, message, SENDING);
      // It is told of right away, or never if the run was deleted.
      setTimeout(() => sent && ((sent = ""), closed || showWaiting()), 3000);
    } catch (error) {
      sent = "";
      if (!closed) showWaiting();
      if (error.kind !== "away") throw error;
      throw new Error("That may not have arrived. If it isn’t above in a moment, send it again.");
    }
  }

  const target = {
    id,
    asks: () => (run?.asks ? "Or say what to do instead" : "Send a message"),
    ready: () => !!run,
    works: () => atWork(run),
    written: () => localStorage.getItem(kept) ?? "",
    keep: (words) => (words ? localStorage.setItem(kept, words) : localStorage.removeItem(kept)),
    chosen: () => ({ model: run?.model, effort: run?.effort }),
    choose,
    whenChosen() {
      if (run.asks) return "What you change applies once you answered.";
      return run.status === "running" && "What you change applies after what the run is doing now.";
    },
    send,
    stop: () => tell(`${base}/stop`),
  };

  /** More about the run, and what can be done with it. */
  function showMore() {
    const { model, level, levels } = thinking(run);
    const props = { rows: 2, value: run.title, ariaLabel: "Name", autocomplete: "off", enterKeyHint: "done" };
    const name = el("textarea", props);
    const wrong = el("p", { className: "problem", hidden: true, role: "alert" });
    name.addEventListener("change", async () => {
      wrong.hidden = true;
      try {
        if (name.value.trim()) await tell(`${base}/name`, { name: name.value.trim() });
        else name.value = run.title;
      } catch (error) {
        wrong.textContent = error.message;
        wrong.hidden = false;
      }
    });
    name.addEventListener("keydown", (event) => {
      if (event.key !== "Enter") return;
      event.preventDefault();
      name.blur();
    });
    const then = (act) => () => {
      node.close();
      act();
    };
    const done = plan.filter(({ status }) => status === "completed").length;
    const thinks = levels.length ? `${model.name}, ${level.name.toLowerCase()} thinking` : model.name;
    const node = sheet(
      "This run",
      el("label", { className: "field" }, name, icon("pencil")),
      wrong,
      el(
        "div",
        { className: "group" },
        choice({ sign: "file", name: "Changes", about: changes.plain(), act: then(() => go(`#/${id}/changes`)) }),
        plan.length > 0 && choice({ sign: "plan", name: "Plan", about: `${done} of ${plan.length} done`, act: then(showPlan) }),
        choice({ sign: "helper", name: "Model", about: thinks, act: then(() => chooseModel(target)) }),
      ),
      el("p", { className: "quiet" }, run.project ? "It works in " : "It works in a folder of its own, ", el("code", {}, run.folder), "."),
    );
  }
  $("about-run").onclick = $("names").onclick = () => run && showMore();

  // Following it.

  for (const part of ["rows", "writing", "question", "pills", "face", "waiting"]) $(part).replaceChildren();
  $("pills").said = "";
  $("news").textContent = "";
  $("writing").hidden = $("live").hidden = $("waiting").hidden = $("fresh").hidden = $("earlier").hidden = true;
  talk.hidden = false;
  showHead();
  writeTo(target);
  toEnd();

  const following = follow(
    () => {
      anew = true;
      return first === null ? base : `${base}?from=${wanted ?? first}`;
    },
    take,
    (trouble) => {
      if (trouble?.kind !== "said") return;
      // Such as that it was deleted. The list says what else is wrong.
      rows.length = 0;
      first = null;
      $("rows").replaceChildren(el("p", { className: "note" }, trouble.message));
      $("question").replaceChildren();
      $("compose").hidden = $("earlier").hidden = $("live").hidden = true;
    },
  );

  // More comes as the user gets near the start of what is here.
  const near = new IntersectionObserver(
    ([{ isIntersecting }]) => {
      if (!isIntersecting || !first || wanted !== null) return;
      wanted = Math.max(0, first - EARLIER);
      following.again();
    },
    { root: talk, rootMargin: "600px 0px 0px" },
  );
  changes.read();
  addEventListener("bell", showPills);

  return {
    id,
    /** Show what it changed, or the conversation. */
    review: changes.show,
    look,
    check() {
      following.check();
      changes.read();
    },
    stop() {
      closed = true;
      callOff();
      removeEventListener("bell", showPills);
      following.stop();
      near.disconnect();
      clearInterval(ticks);
      changes.stop();
      writeTo(null);
    },
  };
}

/** Lay `dialog` over the whole page, which the phone's own way back closes. */
function lay(dialog) {
  dialog.showModal();
  step();
}

$("picture").addEventListener("click", () => $("picture").close());
$("picture").addEventListener("close", unstep);

/** Show a page an agent made, which the Mac cuts off from this one too. */
function openPage(title, src) {
  $("page-title").textContent = title;
  $("page").append(el("iframe", { title, sandbox: "allow-scripts allow-forms", src }));
  lay($("page"));
}

$("close-page").addEventListener("click", () => $("page").close());
$("page").addEventListener("close", () => {
  $("page").querySelector("iframe").remove();
  unstep();
});
