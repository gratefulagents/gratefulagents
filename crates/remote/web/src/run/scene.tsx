// What all parts of a conversation on the screen share.

import { createContext, type ReactNode, use, useSyncExternalStore } from "react";
import { type Conversation, stopping } from "../converse.ts";
import { useStore } from "../store.ts";
import type { Talk } from "../talk.ts";
import { show } from "../ui/sheet.tsx";

export const Scene = createContext<Conversation | null>(null);

export function useScene() {
  const scene = use(Scene);
  if (!scene) throw new Error("This is in no conversation.");
  return scene;
}

/** Shows a sheet that is about the conversation. */
export function useShow() {
  const scene = useScene();
  return (body: ReactNode) => show(<Scene value={scene}>{body}</Scene>);
}

/** What `pick` finds in the conversation, drawn anew only as that changes. */
export function useTalk<T>(pick: (talk: Talk) => T): T {
  const { talk } = useScene();
  return useSyncExternalStore(talk.follow, () => pick(talk.get()));
}

export const useSubagent = (id: string | null) => useTalk(({ subagents }) => subagents.get(id ?? ""));
export const useCommand = (id: string | null) => useTalk(({ commands }) => commands.get(id ?? ""));

/** Whether the user stopped that subagent or command, which is not over yet. */
export function useStopping(id: string) {
  const { id: run } = useScene();
  return useStore(stopping).has(`${run}/${id}`);
}
