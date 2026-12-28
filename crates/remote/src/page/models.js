// What runs can think with, and where new ones can work.

import { el } from "./dom.js";
import { get } from "./net.js";
import { choice, sheet } from "./sheet.js";

/** The models, and the folders a new run can start in, as last told, or the
    `problem` with them. */
export const known = {};

/** Ask for them again. */
export async function learn(what) {
  try {
    known[what] = await get(`/remote/${what}`);
  } catch (error) {
    // The list says when the Mac cannot be reached.
    if (error.kind === "said") known[what] = { problem: error.message };
  }
}

/** The model with the id `model`, the levels it can think at, and the one it
    does if `effort` was chosen last. */
export function thinking({ model: id, effort }) {
  const { models: all = [] } = known.models ?? {};
  // It may be on no list, and there may be none yet.
  const model = all.find((model) => model.id === id) ?? { id, name: id, levels: [] };
  const models = all.includes(model) ? all : [model, ...all];
  const { levels, own, usual } = model;
  const has = (wanted) => levels.find((level) => level.id === wanted);
  const level = has(effort) ?? has(effort ? own : usual) ?? { id: "", name: "Default" };
  return { models, model, level, levels: level.id || !levels.length ? levels : [level, ...levels] };
}

/** Let the user choose what `target` thinks with. */
export function chooseModel(target) {
  const list = el("div", {});
  const level = el("div", { className: "level" });
  const change = (what) => {
    target.choose(what);
    draw();
  };

  function draw() {
    const { models, model, level: now, levels } = thinking(target.chosen());
    const froms = [...new Set(models.map(({ from }) => from))];
    list.replaceChildren(
      ...froms.map((from) =>
        el(
          "section",
          { className: "group" },
          from && el("h3", {}, from),
          models
            .filter((one) => one.from === from)
            .map(({ id, name }) => choice({ name, chosen: id === model.id, act: () => change({ model: id }) })),
        ),
      ),
    );
    const at = levels.indexOf(now);
    level.hidden = levels.length < 2;
    if (level.hidden) return;
    // The same one stays, as it may be what the finger is on.
    const range = level.querySelector("input") ?? el("input", { type: "range", min: 0, step: 1 });
    Object.assign(range, { max: levels.length - 1, value: at, ariaValueText: now.name, ariaLabel: "Thinking" });
    range.style.setProperty("--full", at / (levels.length - 1));
    // While it is moved it only says where it is.
    range.oninput = () => {
      const { name } = levels[range.value];
      range.style.setProperty("--full", range.value / (levels.length - 1));
      level.querySelector("b").textContent = range.ariaValueText = name;
    };
    range.onchange = () => change({ effort: levels[range.value].id });
    const dots = el("span", { className: "dots", ariaHidden: "true" }, levels.map(() => el("i", {})));
    const told = el("p", {}, el("span", {}, "Thinking"), el("b", {}, now.name));
    if (level.contains(range)) {
      level.firstElementChild.replaceWith(told);
      level.querySelector(".dots").replaceWith(dots);
    } else {
      level.replaceChildren(told, el("div", { className: "slide scrolls" }, dots, range));
    }
  }

  draw();
  const about = target.whenChosen?.();
  sheet("Model", about && el("p", { className: "quiet" }, about), list, level).classList.add("models");
}
