// What the Mac has besides the runs: what they can think with, where new ones
// can work, and what they are part of.

import { get, isSaid, told } from "./net.ts";
import { store } from "./store.ts";
import type { Automation, Folder, Level, Model, Models, Project } from "./wire.ts";

type Known<T> = {
  /** As last told, or null until it was. */
  now: T | null;
  problem: string;
};

/** What `path` tells, which is asked for as it may have changed. */
function known<T>(path: string) {
  const it = store<Known<T>>({ now: null, problem: "" });
  async function learn() {
    try {
      const now = await get<T>(path);
      // Nothing is drawn anew if it is the same.
      if (JSON.stringify(now) !== JSON.stringify(it.get().now) || it.get().problem) it.set({ now, problem: "" });
    } catch (error) {
      // The list says when the Mac cannot be reached.
      if (isSaid(error)) it.set({ now: it.get().now, problem: told(error) });
    }
  }
  return { ...it, learn };
}

export const models = known<Models>("/remote/models");
export const folders = known<{ folders: Folder[] }>("/remote/folders");
export const projects = known<{ projects: Project[] }>("/remote/projects");
export const automations = known<{ automations: Automation[] }>("/remote/automations");

/** Forget it all, as this device is let in no more. */
export function forget() {
  for (const it of [models, folders, projects, automations]) it.set({ now: null, problem: "" });
}

export type Chosen = { model?: string | null; effort?: string | null };

/** The model that is `chosen`, the levels it can think at, and the one it does
    if that effort was chosen last. */
export function thinking({ model: id, effort }: Chosen, all: Model[] = models.get().now?.models ?? []) {
  // It may be on no list, and there may be none yet.
  const none: Model = { id: id ?? "", name: id ?? "", from: "", levels: [], usual: null, own: null };
  const model = all.find((model) => model.id === id) ?? none;
  const { levels, own, usual } = model;
  const has = (wanted?: string | null) => levels.find((level) => level.id === wanted);
  const level: Level = has(effort) ?? has(effort ? own : usual) ?? { id: "", name: "Default" };
  return {
    models: all.includes(model) ? all : [model, ...all],
    model,
    level,
    levels: level.id || !levels.length ? levels : [level, ...levels],
  };
}
