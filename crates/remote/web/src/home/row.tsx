import { memo } from "react";
import { Face, type Mood, moodOf } from "../crew.tsx";
import { leads } from "../route.ts";
import { cn } from "../ui/style.ts";
import { Unseen } from "../ui/text.tsx";
import type { Run } from "../wire.ts";
import { ago, sentence } from "../words.ts";

/** What its face says, for who cannot see that. */
const heard = (mood: Mood, words: string | null) =>
  ({
    asks: "Needs your answer.",
    works: "Working.",
    done: "Unread.",
    out: sentence(words ?? "failed"),
    rests: "",
    greets: "",
  })[mood];

/** What it does now or did last. One that ended by itself or was stopped says
    that instead. */
function saysOf({ status, asks, says, words }: Run) {
  const isOver = status === "interrupted" || status === "limit" || status === "stopped" || status === "moved";
  return (!(isOver && !asks) && says) || (words ? sentence(words) : "");
}

/** The line of a run in a list, which leads to it. Among those `within` its
    project it does not name that. */
export const RunRow = memo(function RunRow({
  run,
  time,
  isOpen = false,
  isInstead,
  within = false,
}: {
  run: Run;
  time: number;
  isOpen?: boolean;
  isInstead?: () => boolean;
  within?: boolean;
}) {
  const { id, title, project, updated_at, words } = run;
  const mood = moodOf(run);
  const says = heard(mood, words);
  return (
    <li>
      <a
        {...leads(`#/${id}`, isInstead)}
        aria-current={isOpen ? "page" : undefined}
        className="grid grid-cols-[auto_minmax(0,1fr)_auto] gap-x-3.5 rounded-2xl px-3 py-2.5 no-underline transition-colors duration-150 hover:bg-press/60 focus-visible:-outline-offset-2 press:bg-press aria-[current=page]:bg-press"
      >
        <Face mood={mood} name={id} className="row-span-2 mt-0.75" />
        <span
          className={cn(
            "line-clamp-2 leading-[1.3] text-pretty wrap-anywhere",
            mood === "rests" ? "text-soft" : mood === "works" ? "font-medium" : "font-semibold",
          )}
        >
          {title}
        </span>
        <time className="pt-px font-round text-small text-quiet tabular-nums">{ago(updated_at, time)}</time>
        <span className="col-span-2 truncate pt-0.5 text-small text-quiet">
          {says && <Unseen>{says} </Unseen>}
          {project && !within && <b className="mr-2 font-medium text-soft">{project}</b>}
          <span className={cn(mood === "out" && "text-bad")}>{saysOf(run)}</span>
        </span>
      </a>
    </li>
  );
});
