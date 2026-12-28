// What a run changed, file by file, what the user says about it, and how it
// gets into their history and to others.

import { codeLine, parts } from "./code.js";
import { commentsOf, hasMore, keepComments, sendNow } from "./compose.js";
import { $, atWork, button, el, face, icon, isWidest, many, visible } from "./dom.js";
import { get, tell } from "./net.js";
import { leave } from "./route.js";
import { choice, form, sheet } from "./sheet.js";

/** How often they are read again while the run is at work. */
const AGAIN = 8_000;
/** How long the Mac may take to read them, and to commit or push. */
const READING = 60_000;
const SHIPPING = 180_000;
/** Up to how many lines a file is open from the start, how many that may be of
    all of them, and how many are drawn at a time. */
const SHORT = 300;
const OPEN = 1000;
const DRAWN = 1500;

/** Which line one is, as Rust has it: in the file as it is, or as it was. */
const sideOf = ({ sign, was, is }) => (sign === "-" ? { was } : { is });
const same = (one, other) => one.was === other.was && one.is === other.is;

/** Which lines those are, as the user counts them. */
function linesTold({ from, to }) {
  const [one, other] = [from.is ?? from.was, to.is ?? to.was];
  if (same(from, to)) return `Line ${one}`;
  return `Lines ${Math.min(one, other)}–${Math.max(one, other)}`;
}

const counted = ([added, removed]) => [
  added > 0 && el("b", { className: "more" }, `+${added.toLocaleString("en")}`),
  removed > 0 && el("b", { className: "less" }, `−${removed.toLocaleString("en")}`),
];

/** The name of the file at `path`, and the folder it is in. */
function named(path) {
  const name = path.split("/").pop();
  return [name, path.slice(0, -name.length - 1)];
}

/** Those of the run `id`, which `run()` tells about. `changed` hears when they
    are others. */
export function changesOf(id, run, changed) {
  const base = `/remote/runs/${id}`;
  /** The files as last read, or why they cannot be, and where they stand. */
  let files = null;
  let why = "";
  let shipping = null;
  let shown = false;
  let closed = false;
  let reading = false;
  let again = false;
  let readAt = 0;
  let timer = null;
  /** What is drawn of each, by its path. */
  const drawn = new Map();
  /** The lines the user chose to say something about. */
  let picked = null;

  // Reading them.

  async function read() {
    if (closed || document.visibilityState !== "visible") return;
    if (reading) return void (again = true);
    reading = true;
    readAt = Date.now();
    try {
      ({ files } = await get(`${base}/changes`, READING));
      why = "";
      if (shown) shipping = await get(`${base}/shipping`, READING);
    } catch (error) {
      // The list says when the Mac cannot be reached.
      if (error.kind === "said") [files, shipping, why] = [null, null, error.message];
    }
    reading = false;
    if (closed) return;
    changed();
    if (shown) draw();
    if (!again) return;
    again = false;
    read();
  }

  /** Read them again once that is a while ago. */
  function soon() {
    timer ??= setTimeout(() => {
      timer = null;
      read();
    }, Math.max(0, readAt + AGAIN - Date.now()));
  }

  // Telling of them in a few words.

  /** How many files, lines added and lines removed, if any. */
  function told() {
    if (!files?.length) return null;
    const sum = (at) => files.reduce((sum, { lines }) => sum + (lines?.[at] ?? 0), 0);
    return [files.length, sum(0), sum(1)];
  }

  function words() {
    const [count, ...lines] = told();
    return [el("span", {}, many(count, "file")), ...counted(lines)].filter(Boolean);
  }

  function plain() {
    const now = told();
    if (!now) return why || (files ? "Nothing so far" : "Reading them");
    const [count, added, removed] = now;
    return `${many(count, "file")}, ${many(added, "line")} added and ${removed.toLocaleString("en")} removed`;
  }

  // Showing them.

  function show(on) {
    if (shown === on) return;
    shown = on;
    if (!on) return;
    picked = null;
    drawn.clear();
    $("diffs").replaceChildren();
    $("diffs").scrollTop = 0;
    draw();
    read();
  }

  function draw() {
    $("changed").replaceChildren(...(told() ? words() : []));
    $("files-list").hidden = !(files?.length > 1);
    if (!files?.length) {
      drawn.clear();
      picked = null;
      const [mood, words] = why
        ? ["out", why]
        : files
          ? ["rests", "Nothing has changed since the run started."]
          : ["works", "Reading what changed"];
      $("diffs").replaceChildren(el("div", { className: "empty" }, face(mood), el("p", {}, words)));
      return drawDock();
    }
    let open = 0;
    const nodes = files.map((file, at) => {
      const said = JSON.stringify(file);
      let known = drawn.get(file.path);
      const [added, removed] = file.lines ?? [0, 0];
      const opens = known?.node.open ?? (added + removed <= SHORT && open + added + removed <= OPEN);
      if (opens) open += added + removed;
      if (known?.said === said) return known.node;
      if (picked?.file.path === file.path) picked = null;
      drawn.set(file.path, (known = { said, ...section(file, at, opens) }));
      return known.node;
    });
    for (const path of drawn.keys()) {
      if (!files.some((file) => file.path === path)) drawn.delete(path);
    }
    const list = $("diffs");
    const there = nodes.length === list.children.length && nodes.every((node, at) => node === list.children[at]);
    if (!there) keepPlace(() => list.replaceChildren(...nodes));
    drawComments();
    drawDock();
  }

  /** Do `change`, and leave the file that is in view where it is. */
  function keepPlace(change) {
    const list = $("diffs");
    const top = list.getBoundingClientRect().top + Number.parseFloat(getComputedStyle(list).paddingTop);
    const seen = [...list.children].find((node) => node.getBoundingClientRect().bottom > top);
    const was = seen?.getBoundingClientRect().top;
    change();
    if (seen?.isConnected && list.scrollTop) list.scrollTop += seen.getBoundingClientRect().top - was;
  }

  /** The file, which is the one at `at`, and its lines once it is opened. */
  function section(file, at, open) {
    const { path, was, is, others } = file;
    const [name, folder] = named(path);
    const inside = el("div", { className: "lines" });
    const talk = el("span", { className: "talk" });
    const state = was ? !is && "Deleted" : "New";
    const notAll = "Someone else changed this file too, so not all of this is the run’s.";
    const node = el(
      "details",
      { className: "file" },
      el(
        "summary",
        {},
        icon("caret"),
        el("span", { className: "path" }, el("b", {}, name), folder && el("span", {}, folder)),
        talk,
        state && el("span", { className: "state" }, state),
        ...(file.lines ? counted(file.lines) : []),
      ),
      others && el("p", { className: "others" }, notAll),
      inside,
    );
    const made = { file, node, lines: [], talk, inside };
    node.addEventListener("toggle", () => {
      if (!node.open || inside.childElementCount) return;
      fill(made, at);
      drawComments();
    });
    node.open = open;
    inside.addEventListener("click", ({ target }) => {
      const line = target.closest(".line");
      // Text that is chosen to be copied is not to be talked about.
      if (line && !String(getSelection())) pick(made, line.at);
    });
    return made;
  }

  function fill(made, at) {
    const { file, inside } = made;
    if (file.diff) return lay(made, file.diff);
    if (!file.long) {
      const long = "This is too long to show here. Look at it in the app on your Mac.";
      const why = file.lines ? long : "This is not text, so there are no lines to show.";
      return inside.append(el("p", { className: "note" }, why));
    }
    const wrong = el("p", { className: "problem", hidden: true, role: "alert" });
    const load = button("quietly", async () => {
      load.disabled = wrong.hidden = true;
      try {
        const all = await get(`${base}/changes/${at}`, READING);
        // Another may be in its place by now.
        if (all.path !== file.path) return read();
        inside.replaceChildren();
        lay(made, all.diff ?? "");
        drawComments();
      } catch (error) {
        load.disabled = wrong.hidden = false;
        wrong.textContent = error.message;
      }
    }, "Show it");
    inside.append(el("p", { className: "note" }, "This one is long.", load), wrong);
  }

  /** Lay out the lines of `diff`, the first of them at once. */
  function lay({ file, lines, inside }, diff) {
    const rows = [];
    const kinds = { "+": "added", "-": "removed", " ": "" };
    for (const { about, between, lines: some } of parts(diff, file.path)) {
      if (between || about) {
        const gap = between > 0 && el("span", {}, many(between, "line"));
        rows.push(() => el("div", { className: "gap" }, gap, about && el("code", {}, about)));
      }
      for (const line of some) {
        const at = lines.push(line) - 1;
        rows.push(() => {
          const number = el("button", { type: "button", tabIndex: -1 }, `${line.is ?? line.was}`);
          number.ariaLabel = linesTold({ from: sideOf(line), to: sideOf(line) });
          const sign = el("span", { className: "sign" }, line.sign.replace("-", "−"));
          const className = `line ${kinds[line.sign]}`;
          line.node = el("div", { className }, number, sign, codeLine(line.painted));
          line.node.at = at;
          return line.node;
        });
      }
    }
    if (!rows.length) {
      const why = "Every line is as it was. Only its name or what may be done with it changed.";
      return inside.append(el("p", { className: "note" }, why));
    }
    // As wide as its longest number.
    const last = lines.reduce((last, { was = 0, is = 0 }) => Math.max(last, was, is), 0);
    inside.style.setProperty("--digits", `${`${last}`.length}ch`);
    const more = () => {
      inside.append(...rows.splice(0, DRAWN).map((row) => row()));
      if (!rows.length) return;
      const rest = button("quietly", () => {
        rest.remove();
        more();
        drawComments();
      }, `Show ${many(Math.min(rows.length, DRAWN), "more line")}`);
      inside.append(rest);
    };
    more();
  }

  // Saying something about them.

  /** Choose the line at `at` of a file, or all up to it if one is already. */
  function pick(made, at) {
    const again = !!made && picked?.file === made.file;
    if (!made || (again && picked.from === at && picked.to === at)) picked = null;
    else picked = { file: made.file, lines: made.lines, from: again ? picked.from : at, to: at };
    for (const node of $("diffs").querySelectorAll(".picked")) node.classList.remove("picked");
    for (const { node } of chosen()) node.classList.add("picked");
    drawDock();
  }

  function chosen() {
    if (!picked) return [];
    const { lines, from, to } = picked;
    return lines.slice(Math.min(from, to), Math.max(from, to) + 1);
  }

  const chosenLines = () => ({ from: sideOf(chosen()[0]), to: sideOf(chosen().at(-1)) });

  function comment() {
    const quoted = chosen().map(({ sign, text }) => `${sign === "-" ? "-" : " "}${text}`);
    const about = { path: picked.file.path, lines: chosenLines(), quoted: quoted.join("\n") };
    write(about, (text) => {
      keepComments(id, [...commentsOf(id), { ...about, text }]);
      pick(null);
    });
  }

  /** Let the user write or change what they say about those lines. */
  function write({ path, lines, quoted, text = "" }, keep) {
    const props = { rows: 3, value: text, autofocus: true, placeholder: "Say what should be different here" };
    const box = el("textarea", { ...props, ariaLabel: "Your comment" });
    const act = () => {
      if (!box.value.trim()) throw new Error("Write what should be different first.");
      keep(box.value.trim());
    };
    const where = el("p", { className: "quiet" }, `${linesTold(lines)} of ${named(path)[0]}`);
    // Without the room that all of them have before them, and with their signs
    // only if those tell them apart.
    const all = quoted.split("\n");
    const least = Math.min(...all.map((line) => line.slice(1).search(/\S|$/)));
    const signed = all.some((line) => line[0] === "-");
    const shown = all.map((line) => (signed ? line[0] : "") + line.slice(1 + least));
    const about = el("pre", { className: "text scrolls" }, shown.join("\n"));
    form("Comment", text ? "Save" : "Add comment", act, where, about, el("label", { className: "field" }, box));
    // The keyboard comes up only for what is focused at the user's own tap.
    box.focus();
    box.setSelectionRange(text.length, text.length);
  }

  function drawComments() {
    for (const node of $("diffs").querySelectorAll(".remark")) node.remove();
    const all = commentsOf(id);
    for (const { file, talk, node, lines, inside } of drawn.values()) {
      const mine = all.filter(({ path }) => path === file.path);
      const count = mine.length ? [icon("comment"), `${mine.length}`] : [];
      talk.replaceChildren(...count);
      talk.ariaLabel = mine.length ? many(mine.length, "comment") : null;
      if (!node.open) continue;
      for (const comment of mine) {
        const on = lines.findLast((line) => same(sideOf(line), comment.lines.to))?.node;
        // Without its line it changed since, or that is not laid out yet.
        if (on) on.after(remark(comment));
        else inside.before(remark(comment));
      }
    }
  }

  function remark(comment) {
    const others = () => commentsOf(id).filter((one) => JSON.stringify(one) !== JSON.stringify(comment));
    const change = () => write(comment, (text) => keepComments(id, [...others(), { ...comment, text }]));
    return el(
      "div",
      { className: "remark" },
      el("p", {}, comment.text),
      el(
        "footer",
        {},
        el("span", {}, linesTold(comment.lines)),
        button("quietly", change, "Edit"),
        button("quietly", () => keepComments(id, others()), "Remove"),
      ),
    );
  }

  function commented() {
    if (closed || !shown) return;
    drawComments();
    drawDock();
  }
  addEventListener("comments", commented);

  // Where the work stands, and getting it on.

  function drawDock() {
    const bars = [];
    const comments = commentsOf(id).length;
    if (picked) {
      const clear = button("round", () => pick(null), icon("close"));
      clear.ariaLabel = "Choose no lines";
      const more = picked.from === picked.to && el("small", {}, "Tap another one to take in all up to there");
      const words = el("p", {}, linesTold(chosenLines()), more);
      bars.push([clear, words, button("main", comment, "Comment")]);
    } else {
      if (comments) {
        const along = hasMore() && el("small", {}, "With what else you wrote to this run");
        const send = () => {
          sendNow();
          if (!isWidest()) leave(`#/${id}`);
        };
        bars.push([icon("comment"), el("p", {}, many(comments, "comment"), along), button("main", send, "Send")]);
      }
      if (shipping) {
        const next = shipping.commit ? "committed" : shipping.push && "pushed";
        const waits = next && atWork(run()) && el("small", {}, `It can be ${next} once the run is done`);
        bars.push([icon("branch"), el("p", {}, shipping.told, waits), !waits && ship()]);
      }
    }
    $("ship").hidden = !bars.length;
    $("ship").replaceChildren(...bars.map((bar) => el("div", { className: "standing" }, bar)));
  }

  /** What comes next for the work, if anything. */
  function ship() {
    const { commit, push, pull } = shipping;
    if (commit) return button("main", askCommit, "Commit");
    if (push) return button("main", askPush, "Push");
    const props = { className: "main", href: pull, target: "_blank", rel: "noopener noreferrer" };
    return pull && el("a", props, "Open a pull request");
  }

  function askCommit() {
    const { about, files: names, branch } = shipping.commit;
    const message = el("textarea", { rows: 2, value: run().title });
    const plain = { type: "text", autocomplete: "off", autocapitalize: "off", spellcheck: false };
    const name = el("input", { ...plain, value: branch ?? "" });
    const act = async () => {
      const [words, to] = [message.value.trim(), branch === null ? null : name.value.trim()];
      if (!words) throw new Error("Write what the commit is for.");
      if (to === "") throw new Error("Name the branch it goes on.");
      await done("commit", { message: words, branch: to, files: names });
    };
    form(
      "Commit the run’s work",
      "Commit",
      act,
      el("p", { className: "quiet" }, about),
      el("label", { className: "field" }, el("span", {}, "What it is for"), message),
      branch !== null && el("label", { className: "field" }, el("span", {}, "Branch"), name),
      el(
        "details",
        { className: "names" },
        el("summary", {}, many(names.length, "file"), icon("more")),
        el("ul", {}, names.map((name) => el("li", {}, visible(name)))),
      ),
    );
  }

  function askPush() {
    const { about, branch, shown } = shipping.push;
    form(`Push ${branch}?`, "Push", () => done("push", { shown }), el("p", { className: "quiet" }, about));
  }

  /** Have the Mac do `what`, and look where the work stands then. */
  async function done(what, how) {
    try {
      await tell(`${base}/${what}`, how, SHIPPING);
    } finally {
      read();
    }
  }

  $("files-list").onclick = () => {
    const group = files.map(({ path, lines }) => {
      const [name, about] = named(path);
      const act = () => {
        node.close();
        const { node: file } = drawn.get(path);
        file.open = true;
        file.scrollIntoView();
      };
      const made = choice({ sign: "file", name, about, act });
      made.append(...counted(lines ?? [0, 0]).filter(Boolean));
      return made;
    });
    const node = sheet("Changed files", el("div", { className: "group" }, group));
  };
  $("unreview").onclick = () => leave(`#/${id}`);

  return {
    read,
    soon,
    told,
    words,
    plain,
    show,
    stop() {
      closed = true;
      clearTimeout(timer);
      removeEventListener("comments", commented);
    },
  };
}
