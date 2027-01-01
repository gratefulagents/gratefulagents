// The subagents of a run: a line for each, which leads to its conversation.

import { ChevronRight } from "lucide-react";
import { Face, moodFor } from "../crew.tsx";
import { leads, place } from "../route.ts";
import { useStore } from "../store.ts";
import { isLive } from "../talk.ts";
import { Group } from "../ui/choice.tsx";
import { Sheet } from "../ui/sheet.tsx";
import { cn } from "../ui/style.ts";
import { Lasts, Quiet, Unseen } from "../ui/text.tsx";
import type { Subagent } from "../wire.ts";
import { many } from "../words.ts";
import { Fold, More } from "./fold.tsx";
import { useScene, useStopping, useSubagent, useTalk } from "./scene.tsx";

/** How many faces stand for several of them, and how many of them are all shown
    while one is still at it. */
const FACES = 4;
const FEW = 5;

/** The address of the subagent `id` of the run `run`. */
export const addressOf = (run: string, id: string) => `#/${run}/subagents/${id}`;
/** Whether what is opened beside a run takes the place of what is there. */
export const isInstead = () => place.get().changes || !!place.get().subagent;

export const useIsSubagent = (id: string) => useTalk(({ subagents }) => subagents.has(id));

/** What it does, or what became of it. */
export function Told({ one }: { one: Subagent }) {
  const isStopping = useStopping(one.id) && isLive(one);
  if (isStopping) return "Stopping…";
  return (
    <>
      {one.how === "done" && <Unseen>Done. </Unseen>}
      {one.told}
      {one.code && (
        <>
          {" "}
          <code className="font-mono text-[0.92em]">{one.code}</code>
        </>
      )}
    </>
  );
}

/** The line of a subagent. Those next to each other look like one card. */
export function Member({ id, bare = false }: { id: string; bare?: boolean }) {
  const { id: run } = useScene();
  const one = useSubagent(id);
  const isOpen = useStore(place).subagent === id;
  if (!one) return null;
  return (
    <a
      {...leads(addressOf(run, id), isInstead)}
      aria-current={isOpen ? "page" : undefined}
      className={cn(
        "grid grid-cols-[auto_minmax(0,1fr)_auto_auto] items-center gap-x-3 no-underline focus-visible:-outline-offset-2 aria-[current=page]:bg-press",
        bare ? "-mx-2 rounded-2xl px-2 py-2 hover:bg-press press:bg-press" : "member",
      )}
    >
      <Face mood={moodFor(one.how)} name={id} className="row-span-2 size-8.5" />
      <span className={cn("truncate leading-[1.3]", isLive(one) && "font-medium")}>{one.name}</span>
      <Lasts since={one.since} took={one.took} className="font-round text-tiny text-quiet" />
      <ChevronRight className="col-start-4 row-span-2 row-start-1 -ml-1.5 size-4 text-quiet" />
      <span
        className={cn(
          "col-span-2 col-start-2 row-start-2 truncate text-small text-quiet",
          one.how === "failed" && "text-bad",
        )}
      >
        <Told one={one} />
      </span>
    </a>
  );
}

/** Those asked in a turn that is over. Who is still at it stays in view, and one
    line opens all others. */
export function Asked({ ids }: { ids: string[] }) {
  const all = useTalk(({ subagents }) => subagents);
  const there = ids.flatMap((id) => all.get(id) ?? []);
  const live = there.filter(isLive);
  const isFew = there.length === 1 || (live.length > 0 && there.length <= FEW);
  const [shown, rest] = isFew ? [there, []] : [live, there.filter((one) => !isLive(one))];
  const [first] = rest;
  return (
    <>
      {shown.map(({ id }) => (
        <Member key={id} id={id} />
      ))}
      {first && (
        <Fold
          name={`asked ${first.id}`}
          className="min-h-11 gap-2.5 py-1 text-small text-quiet"
          inside="pb-1"
          line={
            <>
              <span className="flex flex-none">
                {rest.slice(0, FACES).map(({ id, how }) => (
                  <Face key={id} mood={moodFor(how)} name={id} className="size-6 not-first:-ml-1.5" />
                ))}
              </span>
              <span className="grid min-w-0 gap-0.5">
                <span className="flex items-center gap-1 font-round font-semibold text-soft">
                  {live.length ? many(rest.length, "more subagent") : `Asked ${many(rest.length, "subagent")}`}
                  <More />
                </span>
                {rest.some(({ how }) => how !== "done") && <span className="truncate">{counted(rest)}</span>}
              </span>
            </>
          }
        >
          {rest.map(({ id }) => (
            <Member key={id} id={id} />
          ))}
        </Fold>
      )}
    </>
  );
}

/** All of them: those of the latest turn, and those from before. */
export function SubagentsSheet() {
  const all = [...useTalk(({ subagents }) => subagents).values()];
  const now = all.filter((one) => one.when === "now");
  const before = all.filter((one) => one.when === "before").reverse();
  const list = (some: Subagent[]) => some.map(({ id }) => <Member key={id} id={id} bare />);
  return (
    <Sheet title="Subagents">
      {now.length > 0 && <Group title={before.length > 0 && "Latest turn"}>{list(now)}</Group>}
      {before.length > 0 && <Group title={now.length > 0 && "Earlier"}>{list(before)}</Group>}
      {!all.length && <Quiet>There are none any more.</Quiet>}
    </Sheet>
  );
}

const STANDS: [Subagent["how"], string][] = [
  ["working", "working"],
  ["waiting", "waiting"],
  ["failed", "failed"],
  ["ended", "stopped"],
  ["done", "done"],
];

/** How many of `all` stand how. */
export function counted(all: Pick<Subagent, "how">[], words = STANDS) {
  const counts = words.map(([how, said]) => [all.filter((one) => one.how === how).length, said] as const);
  return counts
    .filter(([count]) => count)
    .map((told) => told.join(" "))
    .join(", ");
}
