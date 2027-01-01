// What a run changed in its folder, and where that stands.

import { at } from "./converse.ts";
import { get, isSaid, told } from "./net.ts";
import { type Store, store } from "./store.ts";
import type { ChangedFile, Shipping } from "./wire.ts";
import { count, many } from "./words.ts";

/** How often they are read again while the run is at work. */
const AGAIN = 8_000;
/** How long the Mac may take to read them. */
export const READING = 60_000;

export type Changed = {
  /** The files as last read, or null with a word on `why` they cannot be. */
  files: ChangedFile[] | null;
  why: string;
  shipping: Shipping | null;
};

export type Changes = {
  changed: Store<Changed>;
  read: () => Promise<void>;
  /** Read them again once that is a while ago. */
  soon: () => void;
  /** Whether they are looked at, and not only counted. */
  shows: (on: boolean) => void;
  /** Have `by` make each change, as to leave what is in view where it is. */
  holds: (by: (change: () => void) => void) => void;
};

/** Those of the run `id`. */
export function changesOf(id: string): Changes {
  const changed = store<Changed>({ files: null, why: "", shipping: null });
  let isShown = false;
  let reading = false;
  let again = false;
  let readAt = 0;
  let isSoon = false;
  let hold = (change: () => void) => change();
  const know = (what: Partial<Changed>) => hold(() => changed.set({ ...changed.get(), ...what }));

  async function read() {
    if (document.visibilityState !== "visible") return;
    again = reading;
    if (reading) return;
    reading = true;
    readAt = Date.now();
    try {
      const { files } = await get<{ files: ChangedFile[] }>(`${at(id)}/changes`, READING);
      // What is as it was stays the very same, so that it is not drawn anew.
      const old = new Map(changed.get().files?.map((file) => [JSON.stringify(file), file]));
      know({ files: files.map((file) => old.get(JSON.stringify(file)) ?? file), why: "" });
      if (isShown) know({ shipping: await get<Shipping>(`${at(id)}/shipping`, READING) });
    } catch (error) {
      // The list says when the Mac cannot be reached.
      if (isSaid(error)) know({ files: null, shipping: null, why: told(error) });
    }
    reading = false;
    if (again) await read();
  }

  return {
    changed,
    read,
    soon() {
      if (isSoon) return;
      isSoon = true;
      const act = () => {
        isSoon = false;
        void read();
      };
      setTimeout(act, Math.max(0, readAt + AGAIN - Date.now()));
    },
    shows(on) {
      isShown = on;
    },
    holds(by) {
      hold = by;
    },
  };
}

/** How many lines were added and removed in all. */
export const summed = (files: ChangedFile[]) =>
  files.reduce<[number, number]>(
    ([added, removed], { lines }) => [added + (lines?.[0] ?? 0), removed + (lines?.[1] ?? 0)],
    [0, 0],
  );

/** What changed, in words. */
export function plain({ files, why }: Changed) {
  if (!files) return why || "Reading them";
  if (!files.length) return "Nothing so far";
  const [added, removed] = summed(files);
  return `${many(files.length, "file")}, ${many(added, "line")} added and ${count(removed)} removed`;
}
