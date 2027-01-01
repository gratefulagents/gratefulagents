import { memo } from "react";
import type { How, Run } from "./wire.ts";

/** How the eyes of each are drawn. */
const EYES = {
  asks: "M8.9 10.2v3.6M15.1 10.2v3.6",
  works: "M8.9 10.6v2.8M15.1 10.6v2.8",
  done: "M7.4 12.9q1.5-2.2 3 0M13.6 12.9q1.5-2.2 3 0",
  rests: "M7.6 12.3h2.6M13.8 12.3h2.6",
  out: "M7.7 10.8l2.4 2.4M10.1 10.8l-2.4 2.4M13.9 10.8l2.4 2.4M16.3 10.8l-2.4 2.4",
  greets: "M8.9 10.6v2.8M15.1 10.6v2.8",
};

/** How one of the crew is: it "asks", "works", is "done" with something new to
    read, "rests" since that was read, or is "out". One that "greets" is of no
    run yet. */
export type Mood = keyof typeof EYES;

export function moodOf({ asks, status, unread }: Pick<Run, "asks" | "status" | "unread">): Mood {
  if (asks) return "asks";
  if (status === "running") return "works";
  if (status === "failed" || status === "interrupted" || status === "limit") return "out";
  return unread ? "done" : "rests";
}

/** That of a subagent. There is nothing to read of one but in its run. */
export const moodFor = (how: How): Mood => (how === "working" ? "works" : how === "failed" ? "out" : "rests");

/** Every run and subagent is one of the crew in the logo, whose eyes tell how
    it is. Words beside it say the same. */
export const Face = memo(function Face({
  mood,
  name = "",
  className = "",
}: {
  mood: Mood;
  name?: string;
  className?: string;
}) {
  // Not all of them blink at once.
  const odd = [...name].reduce((sum, letter) => (sum * 31 + letter.charCodeAt(0)) % 5000, 7);
  return (
    <svg className={`face ${className}`} data-mood={mood} viewBox="0 0 24 24" aria-hidden="true">
      <rect x="2.5" y="4.5" width="19" height="15" rx="6.7" />
      <path className="eyes" d={EYES[mood]} style={{ animationDelay: `-${odd}ms` }} />
    </svg>
  );
});

/** What stands for subagents among other signs. */
export const Visor = ({ className = "" }: { className?: string }) => (
  <svg className={`lucide ${className}`} viewBox="0 0 24 24" fill="none" stroke="currentColor" aria-hidden="true">
    <rect x="3" y="5.5" width="18" height="13" rx="5.8" />
    <path d="M9.3 11v2M14.7 11v2" />
  </svg>
);

/** A ring that is full once all of it is `done`. */
export const Ring = ({ done }: { done: number }) => (
  <svg className="size-[1.05rem] -rotate-90 fill-none stroke-4" viewBox="0 0 24 24" aria-hidden="true">
    <circle className="stroke-edge" cx="12" cy="12" r="8.5" />
    {done > 0 && (
      <circle
        className="stroke-blue transition-[stroke-dasharray] duration-500 ease-glide"
        cx="12"
        cy="12"
        r="8.5"
        pathLength="100"
        strokeLinecap="round"
        style={{ strokeDasharray: `${done * 100} 100` }}
      />
    )}
  </svg>
);
