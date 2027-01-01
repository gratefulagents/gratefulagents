// More about a run, and what can be done with it.

import { Cpu, FileDiff, GitPullRequest, ListChecks, Terminal, Undo2 } from "lucide-react";
import { type Changes, plain } from "../changes.ts";
import { at } from "../converse.ts";
import { Visor } from "../crew.tsx";
import { type Chosen, thinking } from "../known.ts";
import { atWork } from "../list.ts";
import { tell } from "../net.ts";
import { go } from "../route.ts";
import { useStore } from "../store.ts";
import { Choice, LinkChoice, Rename } from "../ui/choice.tsx";
import { Sheet } from "../ui/sheet.tsx";
import { Quiet } from "../ui/text.tsx";
import { CommandsSheet } from "./commands.tsx";
import { ModelSheet } from "./model.tsx";
import { doneOf, PlanSheet } from "./plan.tsx";
import { PullsSheet } from "./pulls.tsx";
import { useScene, useShow, useTalk } from "./scene.tsx";
import { counted, isInstead, SubagentsSheet } from "./subagents.tsx";
import { UndoSheet } from "./undo.tsx";

export function MoreSheet({
  changes,
  choose,
  when,
}: {
  changes: Changes;
  choose: (what: Chosen) => void;
  when?: string;
}) {
  const { id } = useScene();
  const show = useShow();
  const run = useTalk((talk) => talk.run);
  const plan = useTalk((talk) => talk.plan);
  const pulls = useTalk((talk) => talk.pulls);
  const subagents = [...useTalk((talk) => talk.subagents).values()];
  const commands = [...useTalk((talk) => talk.commands).values()];
  const hasSaid = useTalk(({ rows, first }) => !!first || rows.some(({ row }) => row.is === "said"));
  const changed = useStore(changes.changed);
  if (!run) return null;
  const { model, level, levels } = thinking(run);
  const [pull] = pulls;
  return (
    <Sheet title="This run">
      <Rename name={run.title} act={(name) => tell(`${at(id)}/name`, { name })} />
      <div>
        <Choice
          sign={<FileDiff />}
          name="Changes"
          about={plain(changed)}
          onClick={() => go(`#/${id}/changes`, isInstead())}
        />
        {subagents.length > 0 && (
          <Choice
            sign={<Visor />}
            name="Subagents"
            about={counted(subagents)}
            leads
            onClick={() => show(<SubagentsSheet />)}
          />
        )}
        {commands.length > 0 && (
          <Choice
            sign={<Terminal />}
            name="Commands"
            about={counted(commands, [
              ["working", "running"],
              ["failed", "failed"],
              ["ended", "stopped"],
              ["done", "ended"],
            ])}
            leads
            onClick={() => show(<CommandsSheet />)}
          />
        )}
        {plan.length > 0 && (
          <Choice
            sign={<ListChecks />}
            name="Plan"
            about={`${doneOf(plan)} of ${plan.length} done`}
            leads
            onClick={() => show(<PlanSheet />)}
          />
        )}
        {pull && pulls.length === 1 && (
          <LinkChoice
            sign={<GitPullRequest />}
            name={`Pull request #${pull.number}`}
            about={pull.title || pull.repo}
            href={pull.url}
          />
        )}
        {pulls.length > 1 && (
          <Choice
            sign={<GitPullRequest />}
            name="Pull requests"
            about={`${pulls.length} were opened`}
            leads
            onClick={() => show(<PullsSheet />)}
          />
        )}
        <Choice
          sign={<Cpu />}
          name="Model"
          about={levels.length ? `${model.name}, ${level.name.toLowerCase()} thinking` : model.name}
          leads
          onClick={() => show(<ModelSheet chosen={run} choose={choose} when={when} />)}
        />
        {hasSaid && !atWork(run) && run.status !== "moved" && (
          <Choice sign={<Undo2 />} name="Undo my last message" leads onClick={() => show(<UndoSheet />)} />
        )}
      </div>
      <Quiet>
        {run.project ? "It works in " : "It works in a folder of its own, "}
        <code className="font-mono text-[0.9em]">{run.folder}</code>.
      </Quiet>
    </Sheet>
  );
}
