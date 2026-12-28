// Starting a run: what it is to do, and where and with what it works.

import { arrived, isSending, problem, refresh, writeTo } from "./compose.js";
import { $, button, el, face, icon } from "./dom.js";
import { runs } from "./home.js";
import { known, learn } from "./models.js";
import { tell } from "./net.js";
import { go, open } from "./route.js";
import { choice, sheet } from "./sheet.js";

/** How long a run may take to start, as it may need a copy of a big folder. */
const STARTING = 300_000;
/** From how many folders on they can be searched. */
const MANY = 8;
const UNCLEAR =
  "It’s not clear whether this started. If it did, it opens here in a moment. If not, send it again.";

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
  arrived("new");
  if (open().run === "new") go(`#/${id}`, true);
}

/** The list may have the one that was sent before its answer comes. */
export function lookForNew() {
  if (runs.has(draft.id)) started(draft.id);
}

/** The box a new run is written in, with what it will work on and with. */
export function begin() {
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
    const shared = " Another run is at work there. In a separate copy, this one would not get in its way.";
    return `It works in ${path} itself.${busy && copies ? shared : ""}`;
  }

  function offer() {
    const now = plan();
    const { folder, copy } = now;
    const starts = isSending("new");
    const said = JSON.stringify([folder, copy, starts, where(now)]);
    if ($("pills").said === said) return;
    $("pills").said = said;
    const copies = button("chip", () => choose({ copy: !copy }), icon(copy ? "check" : "copy"), "Separate copy");
    copies.ariaPressed = copy;
    const chips = [
      folder && button("chip", chooseFolder, icon("folder"), el("span", {}, folder.name), icon("caret")),
      folder?.copies && copies,
    ].filter(Boolean);
    for (const chip of chips) chip.disabled = starts;
    $("pills").replaceChildren(...chips);
    $("fresh").firstElementChild.replaceChildren(face(starts ? "works" : "greets"));
    const starting = copy ? `Making a copy of ${folder?.name}` : "Starting";
    $("task").textContent = starts ? starting : "What should get done?";
    $("where").textContent = where(now);
  }

  function choose(what) {
    change(what);
    problem("");
    refresh();
  }

  function chooseFolder() {
    const { folders } = known.folders;
    const { folder: chosen } = plan();
    const list = el("div", { className: "group" });
    const draw = (words = "") => {
      const found = folders.filter(({ name, path }) => `${name} ${path}`.toLowerCase().includes(words));
      const none = "No folder here fits that. The first run in a folder has to start on your Mac.";
      const choices = found.map((folder) => {
        const { name, path, busy } = folder;
        const about = path ? `${path}${busy ? ", where a run is at work now" : ""}` : "It gets an empty one of its own";
        const act = () => {
          node.close();
          choose({ folder: path ?? "", copy: undefined });
        };
        return choice({ sign: path ? "folder" : "window", name, about, chosen: folder === chosen, act });
      });
      list.replaceChildren(...(choices.length ? choices : [el("p", { className: "quiet" }, none)]));
    };
    const plain = { type: "search", autocomplete: "off", autocapitalize: "off", enterKeyHint: "search" };
    const search = el("input", { ...plain, placeholder: "Find a folder", ariaLabel: "Find a folder" });
    search.addEventListener("input", () => draw(search.value.trim().toLowerCase()));
    draw();
    const field = folders.length > MANY && el("label", { className: "field" }, icon("search"), search);
    const node = sheet("Where it works", field, list);
  }

  async function send({ text, images }) {
    const { folder, ...others } = plan();
    const id = draft.id ?? newId();
    // For when this page is gone before the answer comes.
    keep({ ...draft, id, problem: UNCLEAR });
    try {
      await tell("/remote/runs", { ...others, id, folder: folder.path, text, images }, STARTING);
    } catch (error) {
      // The list said by now that it is there.
      if (draft.id !== id) return;
      if (error.kind !== "away") keep({ ...draft, problem: error.message });
      throw new Error(draft.problem);
    }
    started(id);
  }

  $("title").textContent = "New run";
  $("about").textContent = "";
  $("mood").replaceChildren();
  $("question").replaceChildren();
  $("talk").hidden = $("about-run").hidden = $("latest").hidden = true;
  $("fresh").hidden = false;
  $("names").onclick = null;
  $("pills").said = "";
  writeTo({
    id: "new",
    asks: () => "Describe a task",
    ready: () => !!known.models?.model && !!plan().folder,
    written: () => draft.text ?? "",
    keep: (text) => change({ text }),
    chosen: plan,
    choose,
    offer,
    send,
  });
  if (!isSending("new")) problem(draft.problem);

  async function check() {
    await Promise.all([learn("models"), learn("folders")]);
    if (open().run === "new") refresh();
  }
  check();
  return { id: "new", review() {}, check, stop: () => writeTo(null) };
}
