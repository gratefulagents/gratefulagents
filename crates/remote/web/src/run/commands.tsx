// The commands that were left running, and what they print.

import { Square, Terminal } from "lucide-react";
import { type ReactNode, useEffect, useState } from "react";
import { Text } from "../code.tsx";
import { at, stop } from "../converse.ts";
import { follow, told } from "../net.ts";
import { isLive } from "../talk.ts";
import { Button } from "../ui/button.tsx";
import { Choice, Group } from "../ui/choice.tsx";
import { Sheet } from "../ui/sheet.tsx";
import { cn } from "../ui/style.ts";
import { Lasts, Problem, Quiet } from "../ui/text.tsx";
import type { Command, Printed } from "../wire.ts";
import { useCommand, useScene, useShow, useStopping, useSubagent, useTalk } from "./scene.tsx";

/** What it is called: by its agent, or as it is written. */
const Name = ({ one }: { one: Command }) => one.name ?? <code className="font-mono text-[0.9em]">{one.line}</code>;

/** The line of a command, which opens what it prints. */
function Ran({ id }: { id: string }) {
  const show = useShow();
  const one = useCommand(id);
  const isStopping = useStopping(id);
  if (!one) return null;
  return (
    <Choice
      sign={<Terminal />}
      name={<Name one={one} />}
      about={
        <span className={cn("flex gap-2", one.how === "failed" && "text-bad")}>
          {isStopping && isLive(one) ? "Stopping…" : one.told}
          <Lasts since={one.since} took={one.took} className="font-round text-quiet" />
        </span>
      }
      leads
      onClick={() => show(<OutputSheet id={id} />)}
    />
  );
}

/** Those of `by`, or all of the run's. */
export function CommandsSheet({ by }: { by?: string }) {
  const all = [...useTalk(({ commands }) => commands).values()].filter((one) => !by || one.by === by);
  const now = all.filter((one) => one.when === "now");
  const before = all.filter((one) => one.when === "before").reverse();
  const list = (some: Command[]) => some.map(({ id }) => <Ran key={id} id={id} />);
  return (
    <Sheet title="Commands">
      {now.length > 0 && <Group title={before.length > 0 && "Latest turn"}>{list(now)}</Group>}
      {before.length > 0 && <Group title={now.length > 0 && "Earlier"}>{list(before)}</Group>}
      {!all.length && <Quiet>There are none any more.</Quiet>}
    </Sheet>
  );
}

/** What the command `id` printed, as it does. */
export function OutputSheet({ id }: { id: string }) {
  const { id: run } = useScene();
  /** All of it so far, and whether only what its agent saw is left. */
  const [printed, print] = useState<{ text: string; seen: boolean } | null>(null);
  const [wrong, setWrong] = useState("");
  const listed = useCommand(id);
  const [last, keep] = useState(listed);
  const one = listed ?? last;
  const by = useSubagent(one?.by ?? null);
  const isStopping = useStopping(id);

  useEffect(() => {
    let anew = true;
    const following = follow<Printed>(
      () => {
        anew = true;
        return `${at(run)}/commands/${id}`;
      },
      ({ command, seen, drop, keep: keeps, more }) => {
        const isAll = anew;
        anew = false;
        if (command) keep(command);
        print((before) => ({ text: (isAll ? "" : (before?.text ?? "")).slice(drop, drop + keeps) + more, seen }));
      },
      (trouble) => trouble?.kind === "said" && setWrong(trouble.message),
    );
    return following.stop;
  }, [run, id]);

  if (!one) return <Sheet title="Command">{wrong ? <Problem>{wrong}</Problem> : <Quiet>Loading</Quiet>}</Sheet>;
  const live = isLive(one);
  const halt = () => {
    setWrong("");
    stop(run, "commands", id).catch((error) => setWrong(told(error)));
  };
  const none = live ? "It has printed nothing so far." : "It printed nothing.";
  return (
    <Sheet title={one.name ?? "Command"}>
      <div className="flex min-h-9 items-center gap-2.5">
        <b className={cn("font-round font-semibold", one.how === "failed" && "text-bad")}>
          {isStopping && live ? "Stopping…" : one.told}
        </b>
        <Lasts since={one.since} took={one.took} className="flex-1 font-round text-small text-quiet" />
        {live && !isStopping && (
          <Button look="chip" className="bg-press" onClick={halt}>
            <Square className="fill-current" />
            Stop
          </Button>
        )}
      </div>
      <Problem>{wrong}</Problem>
      <Text text={one.command} name="sh" label="The command" className="max-h-36 bg-ground" />
      {printed?.text && (
        <Text text={printed.text} fromEnd label="What it prints" className="max-h-[48dvh] bg-ground text-ink" />
      )}
      <div role="status" className="empty:hidden">
        {!printed && <Quiet>Loading</Quiet>}
        {printed && !printed.text && <Quiet>{none}</Quiet>}
        {printed?.text && printed.seen && !live && <Quiet>Only what the agent saw of it is left.</Quiet>}
      </div>
      {by && <Quiet>Started by “{by.name}”</Quiet>}
    </Sheet>
  );
}

/** What leads on from the call `id` if that left a command running, or `none`. */
export function SeePrints({ id, none }: { id: string; none: ReactNode }) {
  const show = useShow();
  if (!useCommand(id)) return none;
  return (
    <Button look="chip" className="justify-self-start" onClick={() => show(<OutputSheet id={id} />)}>
      <Terminal />
      See what it prints
    </Button>
  );
}
