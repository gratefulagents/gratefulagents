// At the bottom of what a run changed: what the user says about it, where the
// work stands, and getting that on.

import { ChevronRight, GitBranch, MessageSquareText, X } from "lucide-react";
import { type ReactNode, useState } from "react";
import type { Changes } from "../changes.ts";
import { at } from "../converse.ts";
import { isWidest } from "../device.ts";
import { linesTold, quotedOf, sideOf } from "../diff.ts";
import { atWork } from "../list.ts";
import { tell } from "../net.ts";
import { leave } from "../route.ts";
import { useStore } from "../store.ts";
import { Button, Leads, Round } from "../ui/button.tsx";
import { Area, Field } from "../ui/choice.tsx";
import { FormSheet } from "../ui/sheet.tsx";
import { Quiet } from "../ui/text.tsx";
import type { Shipping } from "../wire.ts";
import { many, visible } from "../words.ts";
import { draftOf, hasMore, write } from "../writing.ts";
import type { Picked } from "./changes.tsx";
import { CommentSheet } from "./comment.tsx";
import { sendTo } from "./pass.ts";
import { useScene, useShow, useTalk } from "./scene.tsx";

/** How long the Mac may take to commit or push. */
const SHIPPING = 180_000;

/** What does `what` for the user, and then looks where the work stands. */
type Ship = (what: "commit" | "push", how: object) => Promise<void>;

export function Standing({
  changes,
  shipping,
  picked,
  clear,
}: {
  changes: Changes;
  shipping: Shipping | null;
  picked: Picked | null;
  clear: () => void;
}) {
  const scene = useScene();
  const { id } = scene;
  const { comments } = useStore(draftOf(id));
  const isAtWork = useTalk(({ run }) => atWork(run));
  const next = shipping?.commit ? "committed" : shipping?.push && "pushed";

  const ship: Ship = async (what, how) => {
    try {
      await tell(`${at(id)}/${what}`, how, SHIPPING);
    } finally {
      void changes.read();
    }
  };
  function sendThem() {
    void sendTo(scene);
    if (!isWidest()) leave(`#/${id}`);
  }

  return (
    <div className="dock">
      <div className="mx-auto grid max-w-[46rem] gap-2">
        {picked && <About picked={picked} clear={clear} />}
        {!picked && comments.length > 0 && (
          <Line
            sign={<MessageSquareText />}
            more={hasMore(id) && "With what else you wrote to this run"}
            act={<Button onClick={sendThem}>Send</Button>}
          >
            {many(comments.length, "comment")}
          </Line>
        )}
        {!picked && shipping && (
          <Line
            sign={<GitBranch />}
            more={next && isAtWork && `It can be ${next} once the run is done`}
            act={!(next && isAtWork) && <Next shipping={shipping} ship={ship} />}
          >
            {shipping.told}
          </Line>
        )}
      </div>
    </div>
  );
}

const Line = ({
  sign,
  more,
  act,
  children,
}: {
  sign: ReactNode;
  more?: ReactNode;
  act?: ReactNode;
  children: ReactNode;
}) => (
  <div className="flex min-h-14 flex-wrap items-center gap-x-3 gap-y-2 rounded-[1.75rem] bg-raised p-1.5 shadow-float inset-ring inset-ring-ink/9 [&>.lucide]:ml-3 [&>.lucide]:text-quiet">
    {sign}
    <p className="min-h-10.5 flex-[99_1_9rem] content-center text-[0.93rem] leading-[1.3] wrap-anywhere">
      {children}
      {more && <small className="block text-tiny text-quiet">{more}</small>}
    </p>
    {act && <span className="grid flex-auto">{act}</span>}
  </div>
);

/** The lines the user picked, to say something about them. */
function About({ picked: { file, lines, from, to }, clear }: { picked: Picked; clear: () => void }) {
  const { id } = useScene();
  const show = useShow();
  const chosen = lines.slice(Math.min(from, to), Math.max(from, to) + 1);
  const [first, last] = [chosen[0], chosen.at(-1)];
  if (!first || !last) return null;
  const about = {
    path: file.path,
    lines: { from: sideOf(first), to: sideOf(last) },
    quoted: quotedOf(chosen),
  };
  const keep = (text: string) => {
    write(id, { comments: [...draftOf(id).get().comments, { ...about, text }] });
    clear();
  };
  return (
    <Line
      sign={
        <Round aria-label="Choose no lines" onClick={clear} className="bg-press inset-ring-0">
          <X />
        </Round>
      }
      more={from === to && "Tap another one to take in all up to there"}
      act={<Button onClick={() => show(<CommentSheet about={about} keep={keep} />)}>Comment</Button>}
    >
      {linesTold(about.lines)}
    </Line>
  );
}

/** What comes next for the work, if anything. */
function Next({ shipping: { commit, push, pull }, ship }: { shipping: Shipping; ship: Ship }) {
  const show = useShow();
  if (commit) return <Button onClick={() => show(<CommitSheet commit={commit} ship={ship} />)}>Commit</Button>;
  if (push) return <Button onClick={() => show(<PushSheet push={push} ship={ship} />)}>Push</Button>;
  return pull && <Leads href={pull}>Open a pull request</Leads>;
}

function CommitSheet({ commit, ship }: { commit: NonNullable<Shipping["commit"]>; ship: Ship }) {
  const { about, files, branch } = commit;
  const title = useTalk(({ run }) => run?.title);
  const [message, setMessage] = useState(title ?? "");
  const [name, setName] = useState(branch ?? "");
  const [words, to] = [message.trim(), branch === null ? null : name.trim()];
  return (
    <FormSheet
      title="Commit the run’s work"
      label="Commit"
      ready={!!words && to !== ""}
      act={() => ship("commit", { message: words, branch: to, files })}
    >
      <Quiet>{about}</Quiet>
      <Field label="What it is for">
        <Area value={message} onChange={({ target }) => setMessage(target.value)} />
      </Field>
      {branch !== null && (
        <Field label="Branch">
          <input
            type="text"
            autoComplete="off"
            autoCapitalize="off"
            spellCheck={false}
            className="outline-none"
            value={name}
            onChange={({ target }) => setName(target.value)}
          />
        </Field>
      )}
      <details className="group text-small">
        <summary className="flex min-h-9 list-none items-center gap-1 font-round font-semibold text-soft [&::-webkit-details-marker]:hidden">
          {many(files.length, "file")}
          <ChevronRight className="size-4 text-quiet transition-[rotate] duration-200 group-open:rotate-90" />
        </summary>
        <ul className="grid gap-1 pt-1 font-mono text-code text-soft">
          {files.map((file) => (
            <li key={file} className="wrap-anywhere">
              {visible(file)}
            </li>
          ))}
        </ul>
      </details>
    </FormSheet>
  );
}

const PushSheet = ({ push: { about, branch, shown }, ship }: { push: NonNullable<Shipping["push"]>; ship: Ship }) => (
  <FormSheet title={`Push ${branch}?`} label="Push" act={() => ship("push", { shown })}>
    <Quiet>{about}</Quiet>
  </FormSheet>
);
