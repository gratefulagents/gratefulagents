// What the user writes: to a run, by its id, to one of its subagents, by
// "<run>/<subagent>", or for a "new" run. None of it is lost as they go
// elsewhere, and its words not even with the page.

import { told } from "./net.ts";
import { place } from "./route.ts";
import { keep, kept, type Store, store } from "./store.ts";
import type { Comment, Message } from "./wire.ts";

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

export type Picture = {
  key: number;
  /** A small one to show, and all of it in base64, once it was read. */
  shown: HTMLCanvasElement | null;
  data: string | null;
};

export type Draft = {
  text: string;
  images: Picture[];
  /** What they said about the run's changes. */
  comments: Comment[];
  sends: boolean;
  /** Whether something was sent just now. */
  calm: boolean;
  problem: string;
};

/** What is sent of one. */
export type Written = { text: string; images: string[]; comments: Comment[] };

const drafts = new Map<string, Store<Draft>>();

export function draftOf(id: string): Store<Draft> {
  const known = drafts.get(id);
  if (known) return known;
  const text = localStorage.getItem(`draft ${id}`) ?? "";
  const comments = kept<Comment[]>(`comments ${id}`, []);
  const draft = store<Draft>({ text, images: [], comments, sends: false, calm: false, problem: "" });
  drafts.set(id, draft);
  return draft;
}

const change = (id: string, what: Partial<Draft>) => draftOf(id).set({ ...draftOf(id).get(), ...what });

/** Have the browser keep what is written now. */
function save(id: string) {
  const { text, comments } = draftOf(id).get();
  if (text) localStorage.setItem(`draft ${id}`, text);
  else localStorage.removeItem(`draft ${id}`);
  if (comments.length) keep(`comments ${id}`, comments);
  else localStorage.removeItem(`comments ${id}`);
}

export function write(id: string, what: Partial<Pick<Draft, "text" | "comments">>) {
  change(id, { ...what, problem: "" });
  save(id);
}

export const wrong = (id: string, problem: string) => change(id, { problem });

/** Whether there is more than comments to send to the run `id`. */
export const hasMore = (id: string) => {
  const { text, images } = draftOf(id).get();
  return !!text.trim() || images.length > 0;
};

/** Whether anything is written that would be lost with the page, or that the
    user is in the middle of. */
export function isWriting() {
  const { run, subagent } = place.get();
  const open = subagent ? `${run}/${subagent}` : run;
  return [...drafts].some(([id, draft]) => {
    const { text, images, sends } = draft.get();
    return images.length > 0 || sends || (id === open && !!text.trim());
  });
}

const both = (one: string, other: string) => [one, other].filter((part) => part.trim()).join("\n\n");

/** Send what is written by `act`. All of it is there again if that fails, in
    front of what was written meanwhile. For what `stays` it never goes. */
export async function send(id: string, act: (written: Written) => Promise<unknown>, stays = false) {
  const { text, images, comments, sends } = draftOf(id).get();
  if (sends) return;
  change(id, { sends: true, problem: "" });
  if (!stays) change(id, { text: "", images: [], comments: [] });
  try {
    await act({ text: text.trim(), images: images.flatMap(({ data }) => data ?? []), comments });
    if (stays) change(id, { text: "", images: [], comments: [] });
  } catch (error) {
    if (!stays) {
      const now = draftOf(id).get();
      change(id, {
        text: both(text, now.text),
        images: [...images, ...now.images],
        comments: [...comments, ...now.comments],
      });
    }
    wrong(id, told(error));
  }
  save(id);
  change(id, { sends: false, calm: true });
  setTimeout(() => change(id, { calm: false }), CALM);
}

/** Write what was sent before again, in front of what is written now. */
export function writeAgain(id: string, { text, images = [] }: Message) {
  write(id, { text: both(text, draftOf(id).get().text) });
  const bytes = (image: string) => Uint8Array.from(atob(image), (letter) => letter.charCodeAt(0));
  void addImages(
    id,
    images.map((image) => new Blob([bytes(image)], { type: "image/png" })),
  );
}

// Images.

let last = 0;

export const leaveOut = (id: string, key: number) =>
  change(id, {
    images: draftOf(id)
      .get()
      .images.filter((one) => one.key !== key),
  });

/** Have `files` go along with what is written now. */
export async function addImages(id: string, files: Blob[]) {
  const room = Math.max(0, MOST - draftOf(id).get().images.length);
  wrong(id, files.length > room ? `A message takes no more than ${MOST} images.` : "");
  for (const file of files.slice(0, room)) {
    const key = ++last;
    const know = (what: Partial<Picture>) =>
      change(id, {
        images: draftOf(id)
          .get()
          .images.map((one) => (one.key === key ? { ...one, ...what } : one)),
      });
    change(id, { images: [...draftOf(id).get().images, { key, shown: null, data: null }] });
    try {
      const image = await createImageBitmap(file);
      know({ shown: drawn(image, 144, 144) });
      know({ data: await small(file.type, image) });
      image.close();
    } catch {
      leaveOut(id, key);
      wrong(id, "This image could not be read. Try another one, or a screenshot of it.");
    }
  }
}

/** `image` as a picture of that size, cut to fit if it has another shape. */
function drawn(image: ImageBitmap, width: number, height: number) {
  const by = Math.max(width / image.width, height / image.height);
  const [across, down] = [image.width * by, image.height * by];
  const canvas = Object.assign(document.createElement("canvas"), { width, height });
  canvas.getContext("2d")?.drawImage(image, (width - across) / 2, (height - down) / 2, across, down);
  return canvas;
}

const saved = (canvas: HTMLCanvasElement, type: string) =>
  new Promise<Blob | null>((done) => canvas.toBlob(done, type, 0.88));

/** `image`, which was a file of that `type`, in base64, and no larger than a run
    can use. */
async function small(type: string, image: ImageBitmap) {
  const by = Math.min(1, SIDE / Math.max(image.width, image.height));
  const canvas = drawn(image, Math.round(image.width * by), Math.round(image.height * by));
  // Text in a screenshot stays sharp, unless that takes too long to send.
  let blob = /png|gif|webp/.test(type) ? await saved(canvas, "image/png") : null;
  if (!blob || blob.size > HEAVY) {
    const context = canvas.getContext("2d");
    if (context) {
      context.globalCompositeOperation = "destination-over";
      context.fillStyle = "white";
      context.fillRect(0, 0, canvas.width, canvas.height);
    }
    blob = await saved(canvas, "image/jpeg");
  }
  if (!blob) throw new Error("The image could not be saved.");
  const read = new FileReader();
  const done = new Promise((done, fail) => Object.assign(read, { onload: done, onerror: fail }));
  read.readAsDataURL(blob);
  await done;
  return String(read.result).split(",")[1] ?? "";
}
