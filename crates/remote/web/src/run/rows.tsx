// What a conversation shows. What there is comes ready from `rows.rs`: a reply
// is HTML by then, and all else is text.

import {
  AppWindow,
  Ban,
  CircleAlert,
  CircleX,
  Clock,
  Eye,
  FileText,
  Globe,
  ListChecks,
  type LucideIcon,
  Pencil,
  Search,
  Terminal,
  Wrench,
} from "lucide-react";
import { memo, type ReactNode, useState } from "react";
import { Patch, Text } from "../code.tsx";
import { at } from "../converse.ts";
import { Visor } from "../crew.tsx";
import { get, now } from "../net.ts";
import { Prose, Written } from "../prose.tsx";
import { Button, Turning } from "../ui/button.tsx";
import { cn } from "../ui/style.ts";
import { Copies } from "../ui/text.tsx";
import type { Call, Image, Kind, Opened, Row } from "../wire.ts";
import { clock, lasted, many } from "../words.ts";
import { SeePrints } from "./commands.tsx";
import { Fold, More, Note } from "./fold.tsx";
import { Steps } from "./plan.tsx";
import { useScene, useTalk } from "./scene.tsx";
import { SlackPreview } from "./slack.tsx";
import { Asked, Member, useIsSubagent } from "./subagents.tsx";
import { Undone } from "./undo.tsx";
import { showImage, showPage } from "./viewer.tsx";

export const Rows = () => useTalk(({ rows }) => rows).map(({ key, row }) => <One key={key} row={row} />);

/** One of them, which is only drawn anew once it says something else. */
const One = memo(function One({ row }: { row: Row }) {
  switch (row.is) {
    case "said":
      return <Bubble when={row.at} images={row.images} text={row.text} className="items-end pt-4.5 pb-3.5" />;
    case "task":
      return (
        <div className="pt-3 pb-2.5">
          <p className="pb-1.5 text-tiny text-quiet">
            {row.first ? "Its task, from the main agent" : "Then, from the main agent"}
          </p>
          <Bubble text={row.text} className="items-start" theirs />
        </div>
      );
    case "reply":
      return (
        <div className="py-1.5">
          <Prose html={row.html} />
          {row.text !== null && (
            <footer className="mt-0.5 flex min-h-9 items-center gap-1 text-tiny text-quiet">
              <Copies text={row.text} />
              {row.at && <time className="font-round">{clock(row.at, now())}</time>}
            </footer>
          )}
        </div>
      );
    case "work":
      return <Work {...row} />;
    case "call":
      return <CallRow {...row} />;
    case "calls":
      return <Calls {...row} />;
    case "subagents":
      return <Asked ids={row.ids} />;
    case "note":
      return <Note failed={row.failed}>{row.text}</Note>;
    case "undone":
      return <Undone />;
    case "asked":
      // It is at the bottom, where the thumb is: `Ask`.
      return null;
  }
});

/** What someone said: the user, or the agent of a subagent, which are `theirs`. */
export function Bubble({
  text,
  images = [],
  when,
  theirs = false,
  waits = false,
  className,
  children,
}: {
  text: string;
  images?: Image[];
  when?: number | null;
  theirs?: boolean;
  /** Whether the agent has not read it yet. */
  waits?: boolean;
  className?: string;
  children?: ReactNode;
}) {
  // The start is enough when it is long.
  const isLong = text.length > 700 || text.split("\n").length > 11;
  const [isAll, setAll] = useState(false);
  return (
    <div className={cn("flex flex-col gap-1.5", className)}>
      {when && <time className="self-center pb-1.5 font-round text-tiny text-quiet">{clock(when, now())}</time>}
      <Pictures images={images} />
      {text && (
        <div
          className={cn(
            "max-w-[min(86%,34rem)] rounded-[1.35rem] px-4 py-2.5 wrap-anywhere whitespace-pre-wrap",
            theirs ? "rounded-bl-lg bg-raised text-soft" : "rounded-br-lg bg-press",
            waits && "bg-transparent text-soft inset-ring-[1.5px] inset-ring-edge",
            isLong && !isAll && "max-h-56 overflow-hidden mask-b-from-72%",
          )}
        >
          <Written text={text} />
        </div>
      )}
      {isLong && (
        <Button look="plain" onClick={() => setAll(!isAll)}>
          {isAll ? "Show less" : "Show all"}
        </Button>
      )}
      {children}
    </div>
  );
}

function Pictures({ images, className }: { images: Image[]; className?: string }) {
  const { id: run } = useScene();
  if (!images.length) return null;
  return (
    <div className={cn("flex flex-wrap gap-2 py-1", className)}>
      {images.map(({ id, width, height }, nth) => {
        const name = images.length > 1 ? `Image ${nth + 1} of ${images.length}` : "Image";
        const src = `${at(run)}/images/${id}`;
        return (
          <button key={`${nth} ${id}`} type="button" className="picture" onClick={() => showImage(src, name)}>
            <img src={src} alt={name} width={width} height={height} loading="lazy" />
          </button>
        );
      })}
    </div>
  );
}

const Failures = ({ failed, refused = 0 }: { failed: number; refused?: number }) => (
  <>
    {failed > 0 && <span className="flex-none">{failed} failed</span>}
    {refused > 0 && <span className="flex-none">{refused} not allowed</span>}
  </>
);

/** All it did before an answer, which few want to see again. */
function Work({ id, took, did, failed, refused }: Extract<Row, { is: "work" }>) {
  const { id: run } = useScene();
  const ask = async () => {
    const { rows } = await get<{ rows: Row[] }>(`${at(run)}/turns/${id}`);
    return rows.map((row, nth) => <One key={nth} row={row} />);
  };
  const line = (
    <span className="grid min-w-0 gap-0.5">
      <span className="flex items-center gap-1 font-round font-semibold text-soft">
        {took === null ? "Worked" : `Worked for ${lasted(took)}`}
        <More />
      </span>
      <span className="flex flex-wrap gap-x-3">
        {did && <span>{did}</span>}
        <Failures failed={failed} refused={refused} />
      </span>
    </span>
  );
  return (
    <div className="py-2 text-small text-quiet">
      <Fold name={`turn ${id}`} line={line} ask={ask} className="py-1" inside="ml-0.5 border-l-2 border-line pl-3.5" />
    </div>
  );
}

/** What each kind of step is drawn as. */
const SIGNS: Partial<Record<Kind, LucideIcon | typeof Visor>> = {
  run: Terminal,
  return: Terminal,
  end: Terminal,
  read: FileText,
  see: Eye,
  edit: Pencil,
  find: Search,
  show: AppWindow,
  web: Globe,
  page: Globe,
  past: Search,
  hand: Visor,
  tell: Visor,
  wait: Visor,
  halt: Visor,
  plan: ListChecks,
};
const STATES: Partial<Record<Call["state"], LucideIcon | typeof Turning>> = {
  now: Turning,
  next: Clock,
  refused: Ban,
  interrupted: CircleAlert,
  failed: CircleX,
};

const line = "flex min-h-9 min-w-0 items-center gap-2 text-small text-quiet";

function CallRow(call: Call) {
  const { id, kind, state, verb, what, code, note, refused, opens, shows, images } = call;
  const { id: run } = useScene();
  const isSubagent = useIsSubagent(id);
  if (kind === "hand" && isSubagent) return <Member id={id} />;
  if (shows) return <Showed id={id} what={what} />;
  const Sign = STATES[state] ?? SIGNS[kind] ?? Wrench;
  const words = (
    <>
      <Sign className={cn("size-[1.1rem]", state === "failed" && "text-bad")} />
      <span className={cn("flex-none", state === "now" && "text-ink")}>{verb}</span>
      <span className={cn("truncate text-soft", code && "font-mono text-[0.9em]")}>{what}</span>
      {note && <span className={cn("flex-none", state === "failed" && "text-bad")}>{note}</span>}
      {opens && <More />}
    </>
  );
  return (
    <div>
      {opens ? (
        <Fold
          name={id}
          line={words}
          stamp={`${state} ${note}`}
          ask={async () => <Whole id={id} call={await get<Opened>(`${at(run)}/calls/${id}`)} />}
          className={line}
          inside="gap-2.5 pl-6.5 text-small text-quiet"
        />
      ) : (
        <div className={line}>{words}</div>
      )}
      {call.slack && <SlackPreview message={call.slack} />}
      {refused && <p className="pb-2 pl-6.5 text-small text-quiet wrap-anywhere">{refused}</p>}
      <Pictures images={images} className="pb-3 pl-6.5" />
    </div>
  );
}

/** All there is to see of the call `id`. */
function Whole({ id, call }: { id: string; call: Opened }) {
  const { detail, patch, plan, page, said, output, from_end, report } = call;
  const parts = [
    detail && (patch ? <Patch key="detail" patch={detail} /> : <Text key="detail" text={detail} />),
    plan && <Steps key="plan" plan={plan} className="gap-2 pt-1" />,
    page && (
      <a key="page" className="text-blue underline" href={page} target="_blank" rel="noopener noreferrer">
        Open the page
      </a>
    ),
    said && <p key="said">{said}</p>,
    output && <Text key="output" text={output} fromEnd={from_end} />,
    report && <Prose key="report" html={report} className="text-soft" />,
  ].filter(Boolean);
  return (
    <div className="grid grid-cols-[minmax(0,1fr)] justify-items-stretch gap-2.5 pb-3">
      {parts}
      <SeePrints id={id} none={!parts.length && <p>It has nothing more to show.</p>} />
    </div>
  );
}

/** Several calls in a row. */
function Calls({ id, did, failed, calls, before }: Extract<Row, { is: "calls" }>) {
  const words = `${many(before, "earlier step")} ${before === 1 ? "is" : "are"} in the app on your Mac.`;
  return (
    <Fold
      name={id}
      className={line}
      inside="pl-6.5"
      line={
        <>
          <Wrench className="size-[1.1rem]" />
          <span className="truncate text-soft">{did}</span>
          <Failures failed={failed} />
          <More />
        </>
      }
    >
      {before > 0 && <Note>{words}</Note>}
      {calls.map((call) => (
        <CallRow key={call.id} {...call} />
      ))}
    </Fold>
  );
}

/** The page `what` that the call `id` showed, to be opened. */
function Showed({ id, what }: { id: string; what: string }) {
  const { id: run } = useScene();
  return (
    <button
      type="button"
      onClick={() => showPage(what, `${at(run)}/pages/${id}`)}
      className="my-2 flex min-h-13 w-full items-center gap-3 rounded-[1.35rem] bg-raised px-4 text-left hover:bg-press press:bg-press"
    >
      <AppWindow className="text-blue" />
      <span className="flex-1 truncate">{what}</span>
      <span className="font-round font-semibold">Open</span>
    </button>
  );
}
