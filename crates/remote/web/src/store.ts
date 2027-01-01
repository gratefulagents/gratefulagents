import { useSyncExternalStore } from "react";

/** A value that parts of the page follow. */
export type Store<T> = {
  get: () => T;
  set: (now: T) => void;
  follow: (hear: () => void) => () => void;
};

export function store<T>(value: T): Store<T> {
  const all = new Set<() => void>();
  return {
    get: () => value,
    set(now) {
      if (Object.is(now, value)) return;
      value = now;
      for (const hear of [...all]) hear();
    },
    follow(hear) {
      all.add(hear);
      return () => all.delete(hear);
    },
  };
}

export const useStore = <T>(from: Store<T>): T => useSyncExternalStore(from.follow, from.get);

/** Something the browser keeps, which is `none` until then. */
export function kept<T>(key: string, none: T): T {
  try {
    return (JSON.parse(localStorage.getItem(key) ?? "null") as T | null) ?? none;
  } catch {
    return none;
  }
}

export const keep = (key: string, value: unknown) => localStorage.setItem(key, JSON.stringify(value));
