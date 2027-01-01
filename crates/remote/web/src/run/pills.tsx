// What there is besides the conversation, in a line above the box.

import { Bell, FileDiff, GitPullRequest, RotateCw, Terminal } from "lucide-react";
import { type ReactNode, useState } from "react";
import { bell, isOffered, turn } from "../bell.ts";
import { type Changes, summed } from "../changes.ts";
import { Face, Ring } from "../crew.tsx";
import { useWide } from "../device.ts";
import { go } from "../route.ts";
import { useStore } from "../store.ts";
import { isLive } from "../talk.ts";
import { Button, Leads } from "../ui/button.tsx";
import type { ChangedFile } from "../wire.ts";
import { count, many } from "../words.ts";
import { wrong } from "../writing.ts";
import { CommandsSheet, OutputSheet } from "./commands.tsx";
import { doneOf, PlanSheet } from "./plan.tsx";
import { PullsSheet } from "./pulls.tsx";
import { useScene, useShow, useTalk } from "./scene.tsx";
import { addressOf, isInstead, SubagentsSheet } from "./subagents.tsx";

export const Pills = ({ children }: { children: ReactNode }) => (
  <div className="scrolls-by -mx-3 flex gap-1.5 px-3 pb-2 empty:hidden wide:mx-0 wide:flex-wrap wide:px-0">
    {children}
  </div>
);

/** How many lines were added and removed. */
export const Counted = ({ lines: [added, removed] }: { lines: NonNullable<ChangedFile["lines"]> }) => (
  <>
    {added > 0 && <span className="flex-none text-good">+{count(added)}</span>}
    {removed > 0 && <span className="flex-none text-bad">−{count(removed)}</span>}
  </>
);

/** The commands that run now, of `by` or all of them. */
export function CommandPill({ by }: { by?: string }) {
  const show = useShow();
  const all = [...useTalk(({ commands }) => commands).values()].filter((one) => isLive(one) && (!by || one.by === by));
  const [one] = all;
  if (!one) return null;
  const isOne = all.length === 1;
  return (
    <Button look="chip" onClick={() => show(isOne ? <OutputSheet id={one.id} /> : <CommandsSheet by={by} />)}>
      <Terminal />
      <span className="truncate">{isOne ? (one.name ?? one.line) : `${all.length} commands running`}</span>
    </Button>
  );
}

/** Those of its subagents that are not over. */
function SubagentPill() {
  const { id: run } = useScene();
  const show = useShow();
  const live = [...useTalk(({ subagents }) => subagents).values()].filter(isLive);
  const [one] = live;
  if (!one) return null;
  const working = live.filter(({ how }) => how === "working").length;
  const words = working ? `${many(working, "subagent")} working` : `${many(live.length, "subagent")} waiting`;
  return (
    <Button
      look="chip"
      className="pl-2.5"
      onClick={() => (live.length === 1 ? go(addressOf(run, one.id), isInstead()) : show(<SubagentsSheet />))}
    >
      <Face mood={working ? "works" : "rests"} name={run} className="size-5.5" />
      {words}
    </Button>
  );
}

/** A way to have it go on or to hear when it is done, who works for it, its
    plan, what it changed and what it sent off. */
export function RunPills({ changes, goOn }: { changes: Changes; goOn: () => Promise<void> }) {
  const { id } = useScene();
  const show = useShow();
  const run = useTalk((talk) => talk.run);
  const isHere = useTalk((talk) => talk.first !== null);
  const plan = useTalk((talk) => talk.plan);
  const pulls = useTalk((talk) => talk.pulls);
  const { files } = useStore(changes.changed);
  const isOffer = isOffered(useStore(bell));
  const isWide = useWide();
  const [busy, setBusy] = useState(false);

  async function again() {
    setBusy(true);
    await goOn();
    setBusy(false);
  }
  const works = run?.status === "running" && !run.asks;
  const rests = isHere && (run?.status === "failed" || run?.status === "interrupted" || run?.status === "stopped");
  const done = doneOf(plan);
  const [pull] = pulls;
  return (
    <Pills>
      {rests && (
        <Button look="chip" busy={busy} onClick={again}>
          {!busy && <RotateCw />}
          Go on
        </Button>
      )}
      <SubagentPill />
      <CommandPill />
      {/* Beside the list, that offers it. */}
      {works && isOffer && !isWide && (
        <Button look="chip" onClick={() => turn(true).then(() => wrong(id, bell.get().why))}>
          <Bell />
          Tell me when it’s done
        </Button>
      )}
      {plan.length > 0 && (
        <Button look="chip" onClick={() => show(<PlanSheet />)}>
          <Ring done={done / plan.length} />
          {done} of {plan.length} done
        </Button>
      )}
      {files && files.length > 0 && (
        <Button look="chip" onClick={() => go(`#/${id}/changes`, isInstead())}>
          <FileDiff />
          {many(files.length, "file")}
          <Counted lines={summed(files)} />
        </Button>
      )}
      {pull && pulls.length === 1 && (
        <Leads look="chip" href={pull.url}>
          <GitPullRequest />
          Pull request #{pull.number}
        </Leads>
      )}
      {pulls.length > 1 && (
        <Button look="chip" onClick={() => show(<PullsSheet />)}>
          <GitPullRequest />
          {many(pulls.length, "pull request")}
        </Button>
      )}
    </Pills>
  );
}
