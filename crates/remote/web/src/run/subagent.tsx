// One of a run's subagents: what it was asked, what it does, and the box to
// tell it more.

import { Ellipsis, Square } from "lucide-react";
import { useEffect, useRef, useState } from "react";
import { checks } from "../connection.ts";
import { at, stop } from "../converse.ts";
import { Face, moodFor } from "../crew.tsx";
import { thinking } from "../known.ts";
import { tell, told } from "../net.ts";
import { leave } from "../route.ts";
import { useStore } from "../store.ts";
import { isLive } from "../talk.ts";
import { Button, Round } from "../ui/button.tsx";
import { Rename } from "../ui/choice.tsx";
import { Sheet } from "../ui/sheet.tsx";
import { Fact, Lasts, Problem } from "../ui/text.tsx";
import type { Subagent } from "../wire.ts";
import { count } from "../words.ts";
import { BackToRun, Bar } from "./bar.tsx";
import { Compose } from "./compose.tsx";
import { tellIt, unread, wasRead } from "./pass.ts";
import { CommandPill, Pills } from "./pills.tsx";
import { Room } from "./room.tsx";
import { Bubble } from "./rows.tsx";
import { Live, Sending } from "./run.tsx";
import { useScene, useShow, useStopping, useSubagent, useTalk } from "./scene.tsx";
import { Told } from "./subagents.tsx";

export function SubagentScreen() {
  const conversation = useScene();
  const { id: run } = conversation;
  const id = conversation.subagent ?? "";
  const to = `${run}/${id}`;
  const one = useSubagent(id);
  const gone = useTalk((talk) => talk.gone);
  const isMoved = useTalk((talk) => talk.run?.status === "moved");
  const show = useShow();
  const isStopping = useStopping(id);
  const works = !!one && isLive(one) && !isStopping;
  const more = () => show(<AboutSheet />);

  useEffect(() => checks.follow(conversation.check), [conversation]);

  // It went with the turn that the user undid.
  const was = useRef(false);
  useEffect(() => {
    if (was.current && !one) leave(`#/${run}`);
    was.current = !!one;
  }, [one, run]);

  return (
    <>
      <Bar
        back={<BackToRun id={run} />}
        face={one && <Face mood={moodFor(one.how)} name={id} className="size-7" />}
        id="beside-title"
        title={one?.name ?? "Subagent"}
        about={one && <Stands one={one} />}
        act={one && more}
      >
        {one && (
          <Round aria-label="More about this subagent" onClick={more}>
            <Ellipsis className="fill-current" />
          </Round>
        )}
      </Bar>
      <Room
        after={
          <>
            <Live works={one?.how === "working"} />
            <Unread to={to} />
            <Sending />
          </>
        }
        dock={
          !gone &&
          !isMoved && (
            <>
              <Pills>
                <CommandPill by={id} />
              </Pills>
              <Compose
                to={to}
                asks="Message this subagent"
                ready={!!one}
                works={works}
                send={() => tellIt(conversation)}
                stop={() => stop(run, "subagents", id)}
              />
            </>
          )
        }
      />
    </>
  );
}

/** How it stands. What it does now is at the end of its conversation. */
function Stands({ one }: { one: Subagent }) {
  const isStopping = useStopping(one.id) && isLive(one);
  if (isStopping) return "Stopping…";
  const isKnown = one.since !== null || one.took !== null;
  if (!isKnown || (one.how !== "working" && one.how !== "done")) return <Told one={one} />;
  return (
    <>
      {one.how === "done" ? "Done in" : "Working for"} <Lasts since={one.since} took={one.took} />
    </>
  );
}

/** What the user told it that it has not read yet. */
function Unread({ to }: { to: string }) {
  const rows = useTalk((talk) => talk.rows);
  const all = useStore(unread).get(to);
  useEffect(() => wasRead(to, rows), [to, rows]);
  return all?.map(({ text }, nth) => (
    <Bubble key={`${nth} ${text}`} text={text} waits className="items-end py-1.5">
      <footer className="px-1.5 text-small text-quiet">Not read yet</footer>
    </Bubble>
  ));
}

function AboutSheet() {
  const { id: run, subagent } = useScene();
  const id = subagent ?? "";
  const one = useSubagent(id);
  const isStopping = useStopping(id);
  const [wrong, setWrong] = useState("");
  if (!one) return <Sheet title="This subagent" />;
  const { model, level } = thinking(one);
  const halt = () => {
    setWrong("");
    stop(run, "subagents", id).catch((error) => setWrong(told(error)));
  };
  return (
    <Sheet title="This subagent">
      <Rename
        name={one.name}
        usual="As its task says"
        act={(name) => tell(`${at(run)}/subagents/${id}/name`, { name })}
      />
      <dl>
        {one.model && (
          <Fact name="Model">
            {model.name}
            {one.effort && <span className="text-quiet"> {level.name}</span>}
          </Fact>
        )}
        <Fact name="Steps">{count(one.steps)}</Fact>
        {one.tokens > 0 && <Fact name="Tokens">{count(one.tokens)}</Fact>}
        <Fact name={isLive(one) ? "At it for" : "Took"}>
          <Lasts since={one.since} took={one.took} />
        </Fact>
      </dl>
      <Problem>{wrong}</Problem>
      {isLive(one) && (
        <Button look="soft" big disabled={isStopping} onClick={halt}>
          <Square className="size-4 fill-current" />
          {isStopping ? "Stopping…" : "Stop this subagent"}
        </Button>
      )}
    </Sheet>
  );
}
