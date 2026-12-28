// The box at the bottom: what the user writes to a run, or for a new one, with
// images and what they said about its changes.

import { $, button, el, hasKeys, icon, many } from "./dom.js";
import { chooseModel, thinking } from "./models.js";
import { go } from "./route.js";

/** How long the longest side of an image may be, as Rust has it. A larger one
    is made smaller here, before it goes over a mobile connection. */
const SIDE = 2048;
/** How many go with one message. */
const MOST = 10;
/** From how many bytes on a picture is not worth keeping exactly as it is. */
const HEAVY = 2 << 20;
/** How long the button does nothing once it sent something, so that a second
    tap does not stop the run. */
const CALM = 700;

/** What this writes to: `converse` in run.js or `begin` in begin.js. It has an
    `id` ("new" for the latter), says what to write (`asks`) and whether it is
    `ready` for that, what was `written` so far, which it is told to `keep`, and
    what model was `chosen`, or to `choose`. It can `send` a message, and
    `stop` if it `works`. With `offer` it shows what else can be chosen. */
export let target = null;

/** The ids of those that something is on its way to. */
const sending = new Set();
/** The images to go with what is written, by where that goes. */
const pictures = new Map();
/** The id of the run that was told to stop, and until when to stay calm. */
let stopping = null;
let calm = 0;

const box = $("text");

/** Write to `to` from now on, or to nothing. */
export function writeTo(to) {
  target = to;
  // What was open stays as it is while it moves out of view.
  if (!to) return;
  stopping = null;
  problem("");
  $("compose").hidden = false;
  box.value = to.written();
  refresh();
}

export const isSending = (id) => sending.has(id);

/** What was sent as `id` got there, whatever becomes of its answer. */
export function arrived(id) {
  sending.delete(id);
  pictures.delete(id);
}

export function problem(message) {
  $("problem").textContent = message ?? "";
  $("problem").hidden = !message;
}

// What the user said about a run's changes goes along with the next message.

export const commentsOf = (id) => JSON.parse(localStorage.getItem(`comments ${id}`) ?? "[]");

export function keepComments(id, comments) {
  if (comments.length) localStorage.setItem(`comments ${id}`, JSON.stringify(comments));
  else localStorage.removeItem(`comments ${id}`);
  refresh();
  dispatchEvent(new Event("comments"));
}

const picturesOf = (id) => pictures.get(id) ?? [];

/** Whether anything is written that would be lost with the page. */
export const isWriting = () => !!box.value.trim() || [...pictures.values()].some((some) => some.length);
/** Whether anything goes along with what was said about the changes. */
export const hasMore = () => !!box.value.trim() || picturesOf(target?.id).length > 0;

/** Show what goes along, and what the button does now. */
export function refresh() {
  if (!target) return;
  const { id } = target;
  const sends = sending.has(id);
  // What is on its way to a run is shown there already.
  const along = !sends || id === "new";
  const [images, comments] = along ? [picturesOf(id), commentsOf(id)] : [[], []];
  $("with").hidden = !images.length && !comments.length;
  $("with").replaceChildren(
    ...images.map((image) => {
      const drop = button("drop", () => leaveOut(id, image), icon("close"));
      drop.ariaLabel = "Remove this image";
      drop.disabled = sends;
      return el("div", { className: "thumb" }, image.shown, drop);
    }),
    comments.length ? aboutChanges(id, comments) : "",
  );
  box.placeholder = box.ariaLabel = target.asks();
  box.readOnly = sends && id === "new";
  $("add").hidden = sends && id === "new";

  const { model, level, levels } = thinking(target.chosen());
  $("thinks").hidden = !model.id;
  $("thinks").disabled = sends && id === "new";
  $("thinks").firstElementChild.replaceChildren(model.name ?? "", " ", levels.length ? el("i", {}, level.name) : "");

  const written = box.value.trim() || images.length || comments.length;
  const stops = !written && !sends && !!target.works?.();
  if (!target.works?.()) stopping = null;
  const does = sends ? "turning" : stops ? "halt" : "up";
  const send = $("send");
  send.ariaLabel = stops ? "Stop" : "Send";
  send.classList.toggle("stops", stops);
  if (send.firstElementChild?.dataset.is !== does) send.replaceChildren(icon(does));
  const wanted = stops ? stopping !== id : written && images.every(({ data }) => data) && target.ready();
  send.disabled = sends || !wanted || Date.now() < calm;
  target.offer?.();
  grow();
}

/** Make room for what is written. */
function grow() {
  box.style.height = "auto";
  box.style.height = `${box.scrollHeight}px`;
}
addEventListener("resize", grow);

/** How many comments go along, which opens them. */
function aboutChanges(id, comments) {
  const words = many(comments.length, "comment");
  const open = button("chip", () => go(`#/${id}/changes`), icon("comment"), words);
  const drop = button("drop", () => keepComments(id, []), icon("close"));
  drop.ariaLabel = `Remove ${words}`;
  return el("div", { className: "thumb wide" }, open, drop);
}

// Images.

/** `image` as a picture of that size, cut to fit if it has another shape. */
function drawn(image, width, height) {
  const by = Math.max(width / image.width, height / image.height);
  const [across, down] = [image.width * by, image.height * by];
  const canvas = el("canvas", { width, height });
  canvas.getContext("2d").drawImage(image, (width - across) / 2, (height - down) / 2, across, down);
  return canvas;
}

const saved = (canvas, type) => new Promise((done) => canvas.toBlob(done, type, 0.88));

/** `file` in base64, no larger than a run can use. */
async function small(file, image) {
  const by = Math.min(1, SIDE / Math.max(image.width, image.height));
  const canvas = drawn(image, Math.round(image.width * by), Math.round(image.height * by));
  // Text in a screenshot stays sharp, unless that takes too long to send.
  let blob = /png|gif|webp/.test(file.type) && (await saved(canvas, "image/png"));
  if (!blob || blob.size > HEAVY) {
    const context = canvas.getContext("2d");
    context.globalCompositeOperation = "destination-over";
    context.fillStyle = "white";
    context.fillRect(0, 0, canvas.width, canvas.height);
    blob = await saved(canvas, "image/jpeg");
  }
  const read = new FileReader();
  const done = new Promise((done, fail) => Object.assign(read, { onload: done, onerror: fail }));
  read.readAsDataURL(blob);
  await done;
  return read.result.split(",")[1];
}

function leaveOut(id, image) {
  pictures.set(id, picturesOf(id).filter((one) => one !== image));
  refresh();
}

/** Have `files` go along with what is written now. */
async function add(files) {
  const { id } = target;
  problem("");
  const room = MOST - picturesOf(id).length;
  if (files.length > room) problem(`A message takes no more than ${MOST} images.`);
  for (const file of files.slice(0, Math.max(0, room))) {
    const image = { shown: el("span", {}, icon("turning")), data: null };
    pictures.set(id, [...picturesOf(id), image]);
    refresh();
    try {
      const read = await createImageBitmap(file);
      image.shown = drawn(read, 144, 144);
      image.data = await small(file, read);
      read.close();
    } catch {
      leaveOut(id, image);
      if (target?.id === id) problem("This image could not be read. Try another one, or a screenshot of it.");
    }
    refresh();
  }
}

/** Write what was sent before again, in front of what is written now. */
export function writeAgain({ text, images = [] }) {
  if (!target) return;
  box.value = [text, box.value].filter((part) => part.trim()).join("\n\n");
  target.keep(box.value);
  const bytes = (image) => Uint8Array.from(atob(image), (letter) => letter.charCodeAt());
  add(images.map((image) => new Blob([bytes(image)], { type: "image/png" })));
  refresh();
  box.focus();
}

$("add")
  .querySelector("input")
  .addEventListener("change", ({ target: input }) => {
    add([...input.files]);
    // The same one can be chosen again.
    input.value = "";
  });

box.addEventListener("paste", (event) => {
  const files = [...event.clipboardData.files].filter(({ type }) => type.startsWith("image/"));
  if (!files.length) return;
  event.preventDefault();
  add(files);
});

// Writing and sending.

box.addEventListener("input", () => {
  problem("");
  target?.keep(box.value);
  refresh();
});

box.addEventListener("keydown", (event) => {
  // On a phone, Return starts a new line. The button is right there.
  const sends = (hasKeys() && !event.shiftKey) || event.metaKey || event.ctrlKey;
  if (event.key !== "Enter" || event.isComposing || !sends) return;
  event.preventDefault();
  // It never stops the run, which is only what the button does.
  if (!$("send").classList.contains("stops")) $("compose").requestSubmit();
});

$("thinks").addEventListener("click", () => chooseModel(target));

$("compose").addEventListener("submit", (event) => {
  event.preventDefault();
  if ($("send").classList.contains("stops")) stop();
  else sendNow();
});

async function stop() {
  const { id } = target;
  stopping = id;
  problem("");
  refresh();
  try {
    await target.stop();
  } catch (error) {
    stopping = null;
    if (target?.id === id) problem(error.message);
  }
  refresh();
}

export function sendNow() {
  if (!$("send").disabled) send();
}

/** Send all that is written. None of it is lost if that fails. */
async function send() {
  const to = target;
  const { id } = to;
  const text = box.value.trim();
  const [images, comments] = [picturesOf(id), commentsOf(id)];
  const isOpen = () => target?.id === id;
  sending.add(id);
  problem("");
  if (id !== "new") box.value = "";
  refresh();
  try {
    await to.send({ text, images: images.map(({ data }) => data), comments });
    pictures.delete(id);
    keepComments(id, []);
    // The user may have gone on writing.
    if (isOpen()) to.keep(id === "new" ? "" : box.value);
    else if (to.written().trim() === text) to.keep("");
  } catch (error) {
    if (isOpen()) {
      if (id !== "new") {
        box.value = [text, box.value].filter((part) => part.trim()).join("\n\n");
        to.keep(box.value);
      }
      problem(error.message);
    }
  } finally {
    sending.delete(id);
    calm = Date.now() + CALM;
    setTimeout(refresh, CALM);
    refresh();
  }
}
