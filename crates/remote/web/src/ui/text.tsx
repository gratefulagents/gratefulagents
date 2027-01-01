import { Check, Copy } from "lucide-react";
import { type ComponentProps, type ReactNode, useEffect, useState } from "react";
import { now } from "../net.ts";
import { reach } from "../reach.ts";
import { useStore } from "../store.ts";
import { lasted } from "../words.ts";
import { cn } from "./style.ts";

/** What went wrong, if anything did. */
export const Problem = ({ className, children }: { className?: string; children?: ReactNode }) =>
  children ? (
    <p role="alert" className={cn("text-small text-bad wrap-anywhere", className)}>
      {children}
    </p>
  ) : null;

export const Quiet = ({ className, ...props }: ComponentProps<"p">) => (
  <p className={cn("text-small text-pretty text-quiet wrap-anywhere", className)} {...props} />
);

/** What only those hear who have the page read out. */
export const Unseen = ({ children }: { children: ReactNode }) => <span className="sr-only">{children}</span>;

/** One thing about something, in a line of its own among others. */
export const Fact = ({ name, children }: { name: string; children: ReactNode }) => (
  <div className="flex min-h-11 items-center justify-between gap-5 border-t border-line py-2 first:border-t-0">
    <dt className="flex-none text-quiet">{name}</dt>
    <dd className="text-right wrap-anywhere">{children}</dd>
  </div>
);

/** For how long something is at it `since` then, or was, if that is known. */
export function Lasts({ since, took, className }: { since?: number | null; took?: number | null; className?: string }) {
  const [, tick] = useState(0);
  // While the Mac is out of reach nobody here knows.
  const isLost = useStore(reach) !== null;
  useEffect(() => {
    if (since == null || isLost) return;
    const ticks = setInterval(() => tick((count) => count + 1), 1000);
    return () => clearInterval(ticks);
  }, [since, isLost]);
  const past = since != null ? now() - since : took;
  return past != null && <time className={cn("flex-none tabular-nums", className)}>{lasted(past)}</time>;
}

/** A button that copies `text`. */
export function Copies({ text, children }: { text: string; children?: ReactNode }) {
  const [isDone, setDone] = useState(false);
  useEffect(() => {
    if (!isDone) return;
    const rest = setTimeout(() => setDone(false), 1600);
    return () => clearTimeout(rest);
  }, [isDone]);
  const copy = () =>
    navigator.clipboard.writeText(text).then(
      () => setDone(true),
      () => {},
    );
  return (
    <button
      type="button"
      aria-label="Copy"
      onClick={copy}
      className="-ml-2.5 inline-flex min-h-9 items-center gap-1.5 px-2.5 font-round text-tiny font-semibold text-quiet hover:text-ink [&>.lucide]:size-[1.05rem]"
    >
      {isDone ? <Check /> : <Copy />}
      {isDone ? "Copied" : children}
    </button>
  );
}
