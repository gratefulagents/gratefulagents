// What a run changed in one file, and what the user says about its lines.

import { ChevronDown, MessageSquareText } from "lucide-react";
import { type CSSProperties, Fragment, type MouseEvent, memo, type ReactNode, useMemo, useState } from "react";
import { READING } from "../changes.ts";
import { Lines, SIDES } from "../code.tsx";
import { at } from "../converse.ts";
import { type Hunk, hunks, type Line, linesTold, placed, sideOf } from "../diff.ts";
import { get, told } from "../net.ts";
import { Button } from "../ui/button.tsx";
import { cn } from "../ui/style.ts";
import { Problem, Quiet, Unseen } from "../ui/text.tsx";
import type { ChangedFile, Comment } from "../wire.ts";
import { many, named } from "../words.ts";
import { draftOf, write } from "../writing.ts";
import type { Picked } from "./changes.tsx";
import { CommentSheet } from "./comment.tsx";
import { Counted } from "./pills.tsx";
import { useScene, useShow } from "./scene.tsx";

/** How many lines of a file are drawn at a time. */
const DRAWN = 1500;

type Props = {
  file: ChangedFile;
  /** Which of them it is, by which the Mac has all of it. */
  nth: number;
  picked: Picked | null;
  pick: (file: ChangedFile, lines: Line[], at: number) => void;
  comments: Comment[];
  /** Reads all of them again. */
  again: () => Promise<void>;
};

export const FileSection = memo(function FileSection({
  isOpen,
  toggle,
  ...props
}: Props & { isOpen: boolean; toggle: (path: string) => void }) {
  const { file, comments } = props;
  const { path, was, is, others, lines } = file;
  const [name, folder] = named(path);
  const state = was ? !is && "Deleted" : "New";
  return (
    <section data-path={path} className="border-t border-line first:border-t-0">
      <h3 className="sticky top-0 z-1 bg-ground font-sans font-normal">
        <button
          type="button"
          aria-expanded={isOpen}
          onClick={() => toggle(path)}
          className="flex min-h-12 w-full items-center gap-2 pr-4 pl-3 text-left text-small focus-visible:-outline-offset-2"
        >
          <ChevronDown className={cn("size-4 text-quiet transition-[rotate] duration-200", !isOpen && "-rotate-90")} />
          <span className="flex min-w-0 flex-1 items-baseline gap-2 whitespace-nowrap">
            <b className="truncate font-semibold">{name}</b>
            {folder && <span className="min-w-0 flex-1 basis-0 truncate text-tiny text-quiet">{folder}</span>}
          </span>
          {comments.length > 0 && (
            <span className="flex items-center gap-1 font-round font-semibold text-blue">
              <MessageSquareText className="size-4" />
              {comments.length}
              <Unseen>{comments.length === 1 ? " comment" : " comments"}</Unseen>
            </span>
          )}
          <span className="flex gap-1.5 font-round text-tiny font-semibold">
            {state && <span className="text-quiet">{state}</span>}
            {lines && <Counted lines={lines} />}
          </span>
        </button>
      </h3>
      {isOpen && others && (
        <Quiet className="px-4 pb-3 text-tiny">
          Someone else changed this file too, so not all of this is the run’s.
        </Quiet>
      )}
      {isOpen && <Inside {...props} />}
    </section>
  );
});

function Inside(props: Props) {
  const { file, nth, again } = props;
  const { id } = useScene();
  /** All of it, if that was left out at first, of the file as it was then. */
  const [whole, know] = useState<{ of: ChangedFile; diff: string } | null>(null);
  const [busy, setBusy] = useState(false);
  const [wrong, setWrong] = useState("");
  const diff = file.diff ?? (whole?.of === file ? whole.diff : null);
  if (diff !== null) return <Diff {...props} diff={diff} />;

  async function load() {
    setBusy(true);
    setWrong("");
    try {
      const all = await get<{ path: string; diff: string | null }>(`${at(id)}/changes/${nth}`, READING);
      // Another may be in its place by now.
      if (all.path === file.path) know({ of: file, diff: all.diff ?? "" });
      else await again();
    } catch (error) {
      setWrong(told(error));
    }
    setBusy(false);
  }
  const none = file.lines
    ? "This is too long to show here. Look at it in the app on your Mac."
    : "This is not text, so there are no lines to show.";
  return (
    <div className="grid justify-items-start gap-2 px-4 pb-4">
      <Quiet>{file.long ? "This one is long." : none}</Quiet>
      {file.long && (
        <Button look="chip" busy={busy} onClick={load}>
          Show it
        </Button>
      )}
      <Problem>{wrong}</Problem>
    </div>
  );
}

function Diff({ file, diff, picked, pick, comments }: Props & { diff: string }) {
  const parts = useMemo(() => hunks(diff), [diff]);
  const lines = useMemo(() => parts.flatMap((part) => part.lines), [parts]);
  const [drawn, draw] = useState(DRAWN);
  const remarks = useMemo(() => placed(comments, lines.slice(0, drawn)), [comments, lines, drawn]);
  if (!lines.length) {
    return (
      <Quiet className="px-4 pb-4">Every line is as it was. Only its name or what may be done with it changed.</Quiet>
    );
  }
  // As wide as its longest number.
  const last = lines.reduce((last, { was = 0, is = 0 }) => Math.max(last, was, is), 0);
  const [from, to] = picked ? [Math.min(picked.from, picked.to), Math.max(picked.from, picked.to)] : [-1, -1];

  function tapped({ target }: MouseEvent) {
    const line = target instanceof Element && target.closest<HTMLElement>("[data-at]");
    // Text that is chosen to be copied is not to be talked about.
    if (line && !String(getSelection())) pick(file, lines, Number(line.dataset.at));
  }

  let start = 0;
  return (
    <div
      className="pb-5 font-mono text-[0.76rem] leading-[1.55]"
      style={{ "--digits": `${`${last}`.length}ch` } as CSSProperties}
      onClick={tapped}
    >
      {remarks.get(-1)?.map((comment) => (
        <Remark key={JSON.stringify(comment)} comment={comment} />
      ))}
      {parts.map((part, nth) => {
        const first = start;
        start += part.lines.length;
        return (
          first < drawn && (
            <Part key={nth} part={part} name={file.path}>
              {(line, code, nth) => {
                const at = first + nth;
                return (
                  at < drawn && (
                    <Fragment key={at}>
                      <Changed line={line} code={code} at={at} isPicked={at >= from && at <= to} />
                      {remarks.get(at)?.map((comment) => (
                        <Remark key={JSON.stringify(comment)} comment={comment} />
                      ))}
                    </Fragment>
                  )
                );
              }}
            </Part>
          )
        );
      })}
      {lines.length > drawn && (
        <Button look="chip" className="mx-4 mt-3" onClick={() => draw(drawn + DRAWN)}>
          Show {many(Math.min(lines.length - drawn, DRAWN), "more line")}
        </Button>
      )}
    </div>
  );
}

const Part = ({
  part: { about, between, lines },
  name,
  children,
}: {
  part: Hunk;
  name: string;
  children: (line: Line, code: ReactNode, nth: number) => ReactNode;
}) => (
  <>
    {(between > 0 || about) && (
      <p className="flex gap-3 overflow-hidden px-4 py-1.5 whitespace-nowrap text-quiet">
        {between > 0 && <span className="flex-none font-sans">{many(between, "line")}</span>}
        {about && <code className="truncate">{about}</code>}
      </p>
    )}
    <Lines lines={lines} name={name} show={children} />
  </>
);

const Changed = memo(function Changed({
  line,
  code,
  at,
  isPicked,
}: {
  line: Line;
  code: ReactNode;
  at: number;
  isPicked: boolean;
}) {
  const side = sideOf(line);
  return (
    <div
      data-at={at}
      className={cn(
        "grid cursor-pointer grid-cols-[calc(var(--digits)+1.35rem)_1.1em_minmax(0,1fr)]",
        isPicked ? "picked" : SIDES[line.sign],
      )}
    >
      <button
        type="button"
        tabIndex={-1}
        aria-label={linesTold({ from: side, to: side })}
        aria-pressed={isPicked}
        className="self-start pr-2.5 text-right text-quiet"
      >
        {line.is ?? line.was}
      </button>
      <span className="sign">{line.sign.replace("-", "−")}</span>
      {code}
    </div>
  );
});

/** What the user says about some lines, below the last of them. */
function Remark({ comment }: { comment: Comment }) {
  const { id } = useScene();
  const show = useShow();
  /** Have `other` in its place, or nothing. */
  const replace = (other?: Comment) => {
    const all = draftOf(id).get().comments;
    write(id, { comments: all.flatMap((one) => (one === comment ? (other ?? []) : one)) });
  };
  return (
    <div className="mx-3 my-2 rounded-[1.2rem] rounded-br-lg bg-press px-4 pt-3 pb-1.5 font-sans text-[0.93rem] leading-[1.4]">
      <p className="wrap-anywhere whitespace-pre-wrap">{comment.text}</p>
      <footer className="flex items-center gap-4.5 text-small text-quiet">
        <span className="flex-1">{linesTold(comment.lines)}</span>
        <Button
          look="plain"
          onClick={() =>
            show(<CommentSheet about={comment} before={comment.text} keep={(text) => replace({ ...comment, text })} />)
          }
        >
          Edit
        </Button>
        <Button look="plain" onClick={() => replace()}>
          Remove
        </Button>
      </footer>
    </div>
  );
}
