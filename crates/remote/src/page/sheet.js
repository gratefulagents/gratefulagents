// What comes up over the page: from the bottom on a phone, where a thumb is,
// and in the middle of a larger screen.

import { button, el, icon } from "./dom.js";

/** How far one is pulled down to close it, or how fast, in pixels a
    millisecond. */
const FAR = 110;
const FAST = 0.45;

let last = 0;

/** Show `children` under `title`, until the user is done with it or it is
    closed. Returns the dialog. */
export function sheet(title, ...children) {
  const id = `sheet-${++last}`;
  const inside = el("div", { className: "inside" }, ...children);
  const node = el(
    "dialog",
    { className: "sheet" },
    el("div", { className: "grip" }),
    el(
      "header",
      {},
      el("h2", { id, tabIndex: -1 }, title),
      button("round", () => node.close(), icon("close")),
    ),
    inside,
  );
  node.setAttribute("aria-labelledby", id);
  node.querySelector("header button").ariaLabel = "Close";
  // Beside it, which counts as the dialog itself.
  node.addEventListener("click", (event) => {
    if (event.target !== node) return;
    const { top, left, right, bottom } = node.getBoundingClientRect();
    const { clientX: x, clientY: y } = event;
    if (x < left || x > right || y < top || y > bottom) node.close();
  });
  node.addEventListener("close", async () => {
    await Promise.allSettled(node.getAnimations({ subtree: true }).map((moving) => moving.finished));
    node.remove();
  });
  pulls(node, inside);
  document.body.append(node);
  node.showModal();
  // Not its first button, which would bring up a ring or a keyboard.
  if (!node.contains(document.activeElement?.closest("[autofocus]"))) node.querySelector("h2").focus();
  return node;
}

/** Close all there is over the page. */
export function closeAll() {
  for (const node of document.querySelectorAll("dialog[open]")) node.close();
}

/** Let `node` be pulled down to close it, unless what is `inside` it scrolls. */
function pulls(node, inside) {
  let from = null;
  let by = 0;
  node.addEventListener(
    "touchstart",
    (event) => {
      const { target, touches, timeStamp } = event;
      const scrolls = inside.contains(target) && inside.scrollTop > 0;
      const own = target.closest("input, textarea, .scrolls");
      by = 0;
      from = scrolls || own || touches.length > 1 ? null : { y: touches[0].clientY, at: timeStamp };
    },
    { passive: true },
  );
  node.addEventListener(
    "touchmove",
    (event) => {
      if (!from) return;
      const now = event.touches[0].clientY - from.y;
      // The first way it goes says which of the two is meant.
      if (!by && now < 0) return void (from = null);
      by = Math.max(0, now);
      node.classList.add("pulled");
      node.style.translate = `0 ${by}px`;
      event.preventDefault();
    },
    { passive: false },
  );
  const let_go = ({ timeStamp, type }) => {
    if (!from) return;
    const fast = by / Math.max(1, timeStamp - from.at) > FAST && by > 24;
    from = null;
    node.classList.remove("pulled");
    node.style.translate = "";
    if (type === "touchend" && (by > FAR || fast)) node.close();
  };
  node.addEventListener("touchend", let_go);
  node.addEventListener("touchcancel", let_go);
}

/** A sheet with a form of `children` that does `act` once the user says so by
    the button called `label`. It stays, and says why, if that fails. */
export function form(title, label, act, ...children) {
  const wrong = el("p", { className: "problem", hidden: true, role: "alert" });
  const does = el("button", { className: "main" }, label);
  const made = el("form", {}, ...children, wrong, does);
  const node = sheet(title, made);
  made.addEventListener("submit", async (event) => {
    event.preventDefault();
    if (does.disabled) return;
    wrong.hidden = does.disabled = true;
    does.replaceChildren(icon("turning"), label);
    try {
      await act();
      node.close();
    } catch (error) {
      wrong.textContent = error.message;
      wrong.hidden = does.disabled = false;
      does.replaceChildren(label);
    }
  });
  return node;
}

/** A line in a sheet that is on or off, with its `input`. It does `act` with
    what the user makes it. */
export function toggle({ sign, name, about, on = false, act }) {
  const input = el("input", { type: "checkbox", checked: on });
  input.setAttribute("switch", "");
  // Browsers that have no switches show the one in our style.
  input.classList.toggle("drawn", !("switch" in input));
  input.addEventListener("change", () => act(input.checked));
  const words = el("span", { className: "name" }, name, about && el("small", {}, about));
  return Object.assign(el("label", { className: "choice" }, sign && icon(sign), words, input), { input });
}

/** A line in a sheet that does `act`: what it is called, and more about it. */
export function choice({ sign, name, about, chosen, danger, act }) {
  const made = button(
    danger ? "choice danger" : "choice",
    act,
    sign && icon(sign),
    el("span", { className: "name" }, name, about && el("small", {}, about)),
    chosen && icon("check"),
  );
  if (chosen !== undefined) made.ariaPressed = !!chosen;
  return made;
}
