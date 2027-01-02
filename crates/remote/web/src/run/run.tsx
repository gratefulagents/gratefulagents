// One run: its conversation, kept up to date, and the box to go on with it.

import { Ellipsis } from "lucide-react";
import { useEffect, useLayoutEffect, useRef, useState } from "react";
import { tidy } from "../bell.ts";
import type { Changes } from "../changes.ts";
import { checks } from "../connection.ts";
import { at } from "../converse.ts";
import { Face, moodOf } from "../crew.tsx";
import { type Chosen, projects } from "../known.ts";
import { atWork } from "../list.ts";
import { tell, told } from "../net.ts";
import { place } from "../route.ts";
import { useStore } from "../store.ts";
import { asked, doing } from "../talk.ts";
import { isInView, whenThere } from "../there.ts";
import { Button, Round } from "../ui/button.tsx";
import { Lasts } from "../ui/text.tsx";
import type { Message } from "../wire.ts";
import { writeAgain, wrong } from "../writing.ts";
import { BackToRuns, Bar } from "./bar.tsx";
import { Compose } from "./compose.tsx";
import { MoreSheet } from "./more.tsx";
import { pass, SENDING, sendTo } from "./pass.ts";
import { RunPills } from "./pills.tsx";
import { Ask } from "./question.tsx";
import { Room } from "./room.tsx";
import { Bubble } from "./rows.tsx";
import { useScene, useShow, useTalk } from "./scene.tsx";

export function RunScreen({ changes }: { changes: Changes }) {
  const conversation = useScene();
  const { id } = conversation;
  const base = at(id);
  const run = useTalk((talk) => talk.run);
  const gone = useTalk((talk) => talk.gone);
  const rows = useTalk((talk) => talk.rows);
  const show = useShow();
  const works = run?.status === "running" && !run.asks;
  const steers = useStore(projects).now?.projects.some(({ coordinator }) => coordinator === id);

  // What the user sent is told of by now.
  const saids = useTalk(({ rows, waiting }) => rows.filter(({ row }) => row.is === "said").length + waiting.length);
  const before = useRef(saids);
  useLayoutEffect(() => {
    if (before.current !== saids) conversation.sent.set("");
    before.current = saids;
  }, [conversation, saids]);

  // What it changed is read again as it goes on.
  const status = run?.status;
  useEffect(() => {
    if (status) void changes.read();
  }, [changes, status]);
  useEffect(() => {
    if (rows.length && atWork(conversation.talk.get().run)) changes.soon();
  }, [changes, conversation, rows]);
  useEffect(
    () =>
      checks.follow(() => {
        conversation.check();
        void changes.read();
      }),
    [conversation, changes],
  );

  useSeen();

  /** Change what it thinks with, from its next turn on. */
  async function choose(what: Chosen) {
    if (!run) return;
    const { model, effort } = run;
    conversation.know({ model: what.model ?? model, effort: what.effort ?? effort });
    wrong(id, "");
    try {
      await tell(`${base}/model`, what);
    } catch (error) {
      conversation.know({ model, effort });
      wrong(id, told(error));
    }
  }
  const when = run?.asks
    ? "What you change applies once you answered."
    : run?.status === "running"
      ? "What you change applies after what the run is doing now."
      : undefined;
  const more = () => show(<MoreSheet changes={changes} choose={choose} when={when} />);

  return (
    <>
      <Bar
        back={<BackToRuns id={id} />}
        face={run && <Face mood={moodOf({ ...run, unread: false })} name={id} className="size-7" />}
        id="run-title"
        title={run?.title}
        about={run && (steers ? "Project conversation" : run.project || "No folder")}
        act={run ? more : undefined}
      >
        {run && (
          <Round aria-label="More about this run" onClick={more}>
            <Ellipsis className="fill-current" />
          </Round>
        )}
      </Bar>
      <Room
        after={
          <>
            <Live works={works} />
            <Waiting works={works} />
            <Sending />
          </>
        }
        dock={
          !gone &&
          run?.status !== "moved" && (
            <>
              <Ask />
              <RunPills
                changes={changes}
                goOn={() =>
                  pass(conversation, { text: "Go on.", images: [], comments: [] }).catch((error) =>
                    wrong(id, told(error)),
                  )
                }
              />
              <Compose
                to={id}
                asks={run?.asks ? "Or say what to do instead" : "Send a message"}
                ready={!!run}
                works={atWork(run)}
                send={() => sendTo(conversation)}
                stop={() => tell(`${base}/stop`)}
                chosen={run ?? {}}
                choose={choose}
                whenChosen={when}
              />
            </>
          )
        }
      />
      <News />
    </>
  );
}

/** What the agent does now, while it is at work. */
export function Live({ works }: { works: boolean }) {
  const { id, subagent } = useScene();
  const isHere = useTalk((talk) => talk.first !== null);
  const does = useTalk(doing);
  const since = useTalk((talk) => talk.now.since);
  if (!works || !isHere) return null;
  return (
    <p className="flex items-center gap-2.5 pt-3 pb-1.5 font-round font-medium text-soft">
      <Face mood="works" name={subagent ?? id} className="size-7" />
      <span className="truncate">{does}</span>
      <Lasts since={since} className="text-small text-quiet" />
    </p>
  );
}

/** What the user sent, until the Mac tells of it. */
export function Sending() {
  const sent = useStore(useScene().sent);
  if (!sent) return null;
  return (
    <Bubble text={sent} waits className="items-end py-1.5">
      <footer className="px-1.5 text-small text-quiet">Sending</footer>
    </Bubble>
  );
}

/** What the user sent that the agent has not read yet. */
function Waiting({ works }: { works: boolean }) {
  const { id } = useScene();
  const waiting = useTalk((talk) => talk.waiting);
  const [busy, setBusy] = useState(false);
  const by = async (act: () => Promise<unknown>) => {
    setBusy(true);
    wrong(id, "");
    await act().catch((error) => wrong(id, told(error)));
    setBusy(false);
  };
  /** Have the agent read them now, rather than after what it does. */
  const hurry = () => by(() => tell(`${at(id)}/hurry`));
  const takeBack = (nth: number, text: string) =>
    by(async () => writeAgain(id, await tell<Message>(`${at(id)}/unsend`, { at: nth, text }, SENDING)));
  return waiting.map((text, nth) => (
    <Bubble key={`${nth} ${text}`} text={text} waits className="items-end py-1.5">
      <footer className="flex items-center gap-4 px-1.5 text-small text-quiet">
        <span>{works ? "Up next" : "Not read yet"}</span>
        <Button look="plain" className="text-ink" disabled={busy} onClick={() => takeBack(nth, text)}>
          Take back
        </Button>
        {works && nth === waiting.length - 1 && (
          <Button look="plain" className="text-ink" disabled={busy} onClick={hurry}>
            Send now
          </Button>
        )}
      </footer>
    </Bubble>
  ));
}

/** Once the user is there and has the run before them, they have seen what is
    new. */
function useSeen() {
  const conversation = useScene();
  const { id } = conversation;
  const isHere = useTalk((talk) => talk.first !== null);
  const unread = useTalk(({ run }) => run?.unread);
  const question = useTalk((talk) => (talk.run?.asks ? asked(talk)?.event : undefined));
  const seen = useRef<number>(undefined);
  const where = useStore(place);
  useEffect(() => {
    const isNew = unread || (question !== undefined && question !== seen.current);
    if (!isNew || !isHere || !isInView(id)) return;
    return whenThere(() => {
      seen.current = question;
      conversation.know({ unread: false });
      // If this does not get there, it is said the next time.
      tell(`${at(id)}/seen`).then(
        () => tidy(),
        () => {},
      );
    });
  }, [conversation, id, isHere, unread, question, where]);
}

/** Says what became of the run to who has the page read out. */
function News() {
  const asks = useTalk(({ run }) => run?.asks);
  const status = useTalk(({ run }) => run?.status);
  const [news, tellNews] = useState("");
  const was = useRef({ asks, status });
  useEffect(() => {
    const before = was.current;
    was.current = { asks, status };
    if (asks && before.asks === false) tellNews("This run needs your answer.");
    else if (before.status === "running" && status === "done") tellNews("Done.");
  }, [asks, status]);
  return (
    <p role="status" className="sr-only">
      {news}
    </p>
  );
}
