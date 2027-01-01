import type { Folder, Models } from "./wire.ts";

/** What the user chose for the next run, as far as they did. */
export type Wish = {
  /** The path of the folder, or empty for none. */
  folder?: string;
  copy?: boolean;
  model?: string | null;
  effort?: string | null;
  /** What was sent, and as which run: the same one again makes no second. */
  sent?: { id: string; what: string } | null;
};

/** What a new run gets: what the user chose, as far as it is there, and else
    what the Mac has for new ones. */
export function planned(wish: Wish, folders: Folder[], models: Models | null) {
  const folder = folders.find(({ path }) => (path ?? "") === wish.folder) ?? folders[0];
  return {
    folder,
    copy: !!folder?.copies && (wish.copy ?? folder.copy),
    model: models?.models.find(({ id }) => id === wish.model)?.id ?? models?.model,
    effort: wish.effort ?? models?.effort ?? null,
  };
}

/** Where a run in that `folder` works, in words. */
export function where({ folder, copy }: Pick<ReturnType<typeof planned>, "folder" | "copy">) {
  if (!folder) return "";
  const { path, copies, busy } = folder;
  if (!path) return "It works in an empty folder of its own, which is deleted with the run.";
  if (copy) return `It works in a separate copy of ${path} as it is now. Your files there stay as they are.`;
  const shared = " Another run is at work there. In a separate copy, this one would not get in its way.";
  return `It works in ${path} itself.${busy && copies ? shared : ""}`;
}
