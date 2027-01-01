// The tasks that new runs get again and again, or the conversation of a project.

import { Clock, Pause, Play } from "lucide-react";
import { useEffect, useState } from "react";
import { newId } from "../begin.ts";
import { automations, thinking } from "../known.ts";
import { atWork } from "../list.ts";
import { now, tell, told } from "../net.ts";
import { go, place } from "../route.ts";
import { minute, runs } from "../runs.ts";
import { useStore } from "../store.ts";
import { Button } from "../ui/button.tsx";
import { Choice, Group } from "../ui/choice.tsx";
import { Sheet, show } from "../ui/sheet.tsx";
import { Fact, Problem, Quiet } from "../ui/text.tsx";
import type { Automation } from "../wire.ts";
import { clock, comes, sentence } from "../words.ts";
import { RunRow } from "./row.tsx";

/** How long a run may take to start, as it may need a copy of a big folder. */
const STARTING = 300_000;

/** When it is next, or why it is not for now. */
const next = ({ next_at, rests }: Automation, comes: (at: number) => string) =>
  next_at === null ? "Paused" : rests ? "Paused while its project is archived" : comes(next_at);

export function AutomationsSheet() {
  const { now: known, problem } = useStore(automations);
  const all = known?.automations ?? [];
  useStore(minute);
  return (
    <Sheet title="Automations">
      {all.length > 0 && (
        <div>
          {all.map((one) => (
            <Choice
              key={one.id}
              sign={one.next_at === null ? <Pause /> : <Clock />}
              name={one.name}
              about={
                <>
                  <span className="block">{one.every}</span>
                  {one.problem ? (
                    <span className="line-clamp-2 text-bad">Couldn’t start: {one.problem}</span>
                  ) : (
                    next(one, (at) => `Next ${comes(at, now())}`)
                  )}
                </>
              }
              leads
              onClick={() => show(<AutomationSheet id={one.id} />)}
            />
          ))}
        </div>
      )}
      <Problem>{problem}</Problem>
      <Quiet>
        Each starts a fresh run on your Mac or writes to a project’s conversation, also while the app is closed. You can
        add and change them in the app there.
      </Quiet>
    </Sheet>
  );
}

function AutomationSheet({ id }: { id: string }) {
  const all = useStore(runs);
  const time = useStore(minute);
  const listed = useStore(automations).now?.automations.find((one) => one.id === id);
  // One that was deleted meanwhile stays to be read.
  const [one, keep] = useState(listed);
  if (listed && listed !== one) keep(listed);
  const [busy, setBusy] = useState<"run" | "turn" | null>(null);
  const [wrong, setWrong] = useState("");
  useEffect(() => void automations.learn(), []);
  if (!one) return <Sheet title="Automation" />;

  const { name, prompt, every, folder, copy, model: id_, effort, next_at, problem, recent, version } = one;
  const { model, level } = thinking({ model: id_, effort });
  const isAtWork = recent.some(({ run }) => atWork(all.get(run)));
  const isPaused = next_at === null;

  async function act(as: typeof busy, what: unknown, patience?: number) {
    setBusy(as);
    setWrong("");
    try {
      await tell(`/remote/automations/${id}`, { version, what }, patience);
      return true;
    } catch (error) {
      setWrong(told(error));
      return false;
    } finally {
      // It is another version of it by now, or was changed elsewhere.
      await automations.learn();
      setBusy(null);
    }
  }
  async function run() {
    const run = newId();
    if (!(await act("run", { run }, STARTING))) return;
    // What is written to a conversation starts no run of its own.
    const last = automations.get().now?.automations.find((one) => one.id === id)?.recent[0];
    go(`#/${last?.run ?? run}`, !!place.get().run);
  }

  return (
    <Sheet
      title={name}
      foot={
        <div className="grid grid-cols-2 gap-2.5">
          <Button
            look="soft"
            big
            busy={busy === "turn"}
            disabled={!listed || busy !== null}
            onClick={() => act("turn", isPaused ? "resume" : "pause")}
          >
            {isPaused ? "Resume" : "Pause"}
          </Button>
          <Button big busy={busy === "run"} disabled={!listed || isAtWork || busy !== null} onClick={run}>
            {busy !== "run" && <Play className="size-4 fill-current" />}
            Run now
          </Button>
        </div>
      }
    >
      {problem && <Problem>Couldn’t start: {problem}</Problem>}
      <Problem>{wrong}</Problem>
      {isAtWork && <Quiet>A run of it is still at work or waits for you, so another can’t start now.</Quiet>}
      <p className="rounded-2xl bg-press px-4 py-3 text-pretty wrap-anywhere whitespace-pre-wrap">{prompt}</p>
      <dl>
        <Fact name="When">{every}</Fact>
        <Fact name="Next run">{next(one, (at) => sentence(comes(at, time)))}</Fact>
        <Fact name="Where">{folder ? (copy ? `A copy of ${folder}` : folder) : "No folder"}</Fact>
        <Fact name="Model">
          {model.name}
          {level.id && <span className="text-quiet"> {level.name}</span>}
        </Fact>
      </dl>
      {recent.length > 0 && (
        <Group title="Recent runs">
          <ul className="-mx-3">
            {recent.map(({ run: id, at }) => {
              const run = all.get(id);
              // One that is on the list no more has nothing to open.
              return run ? (
                <RunRow key={id} run={{ ...run, updated_at: at }} time={time} isInstead={() => !!place.get().run} />
              ) : (
                <li key={id} className="px-3 py-2.5 text-small text-quiet">
                  {clock(at, time)}, not on the list any more
                </li>
              );
            })}
          </ul>
        </Group>
      )}
    </Sheet>
  );
}
