import type { Folder, Models, Project } from "./wire.ts";

/** What the user chose for the next run, as far as they did. */
export type Wish = {
  /** The path of the folder, or empty for none. */
  folder?: string;
  /** The id of the project it was begun in. */
  project?: string;
  copy?: boolean;
  model?: string | null;
  effort?: string | null;
  /** What was sent, and as which run: the same one again makes no second. */
  sent?: { id: string; what: string } | null;
};

/** What a new run gets: what the user chose, as far as it is there, and else
    what the Mac has for new ones. What is begun in a project stays in it. So it
    has no folder while the `projects` are not known, nor once its own is `gone`,
    until the user chooses one. */
export function planned(wish: Wish, folders: Folder[], models: Models | null, projects: Project[] | null = []) {
  const project = projects?.find(({ id }) => id === wish.project);
  const none = folders.find(({ path }) => !path);
  // The last used of its folders, if it has any.
  const own = folders.find(({ path }) => path && project?.folders.includes(path)) ?? none;
  const chosen = folders.find(({ path }) => (path ?? "") === wish.folder);
  const isLost = !!wish.project && !project && !chosen?.path;
  const folder = isLost ? undefined : (chosen ?? (project ? own : folders[0]));
  return {
    folder,
    // A folder says by itself which one it is part of.
    project: folder && !folder.path ? project : undefined,
    gone: isLost && !!projects,
    copy: !!folder?.copies && (wish.copy ?? folder.copy),
    model: models?.models.find(({ id }) => id === wish.model)?.id ?? models?.model,
    effort: wish.effort ?? models?.effort ?? null,
  };
}

/** Where a run in that `folder` works, in words. */
export function where({ folder, project, gone, copy }: Omit<ReturnType<typeof planned>, "model" | "effort">) {
  if (gone) return "Its project was deleted or archived. Choose where it works instead.";
  if (!folder) return "";
  const { path, copies, busy } = folder;
  const part = project ? `It is part of ${project.name}. ` : "";
  if (!path) return `${part}It works in an empty folder of its own, which is deleted with the run.`;
  if (copy) return `It works in a separate copy of ${path} as it is now. Your files there stay as they are.`;
  const shared = " Another run is at work there. In a separate copy, this one would not get in its way.";
  return `It works in ${path} itself.${busy && copies ? shared : ""}`;
}
