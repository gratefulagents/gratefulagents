// Showing what was written: code in its colours, patches, and text as it is.

import { type CSSProperties, memo, type ReactNode, useEffect, useLayoutEffect, useMemo, useRef } from "react";
import { type Line, patched } from "./diff.ts";
import { store, useStore } from "./store.ts";
import { cn } from "./ui/style.ts";
import { Copies } from "./ui/text.tsx";

/** A few letters of the same kind. */
export type Token = { kind: string; text: string };

/** Longer than this, code keeps one colour, as a phone would stall on it. */
const LONGEST = 60_000;
/** How far in, in letters, what is left of a line goes on at most. */
const DEEP = 16;

type Paint = typeof import("./paint.ts").paint;
const painter = store<{ paint: Paint } | null>(null);

/** What paints code as `name` is, once that is here. */
function usePaint(name?: string): Paint | null {
  const painter_ = useStore(painter);
  useEffect(() => {
    if (!name || painter.get()) return;
    import("./paint.ts").then(
      ({ paint }) => painter.set({ paint }),
      () => {},
    );
  }, [name]);
  return name ? (painter_?.paint ?? null) : null;
}

const plain = (code: string): Token[][] => code.split("\n").map((text) => [{ kind: "", text }]);
const painted = (code: string, name: string, paint: Paint | null) =>
  (code.length <= LONGEST && paint?.(code, name)) || plain(code);

const Tokens = ({ line }: { line: Token[] }) =>
  line.map(({ kind, text }, at) =>
    kind ? (
      <span key={at} className={kind}>
        {text}
      </span>
    ) : (
      text
    ),
  );

/** Code called `name`, or as it is without one. */
function Painted({ code, name = "" }: { code: string; name?: string }) {
  const paint = usePaint(name);
  const lines = useMemo(() => painted(code, name, paint), [code, name, paint]);
  return lines.map((line, at) => [at > 0 && "\n", <Tokens key={at} line={line} />]);
}

/** Code in a reply, to be copied. */
export const Code = memo(function Code({ code, name }: { code: string; name: string }) {
  return (
    <figure className="overflow-hidden rounded-2xl bg-raised">
      <div className="flex min-h-9 items-center justify-between px-3.5 text-tiny text-quiet">
        <span>{name}</span>
        <Copies text={code}>Copy</Copies>
      </div>
      <pre
        className="overflow-x-auto overscroll-x-contain px-3.5 pb-3.5 font-mono text-[0.8rem] leading-normal"
        tabIndex={0}
      >
        <code>
          <Painted code={code} name={name} />
        </code>
      </pre>
    </figure>
  );
});

export const box =
  "max-h-[52dvh] overflow-auto overscroll-contain rounded-2xl bg-raised px-3.5 py-3 font-mono text-code text-soft wrap-anywhere whitespace-pre-wrap";

/** Text in a box of its own, exactly as it is. With `fromEnd` its end is what
    matters, which stays in view as more comes unless the user went up. */
export function Text({
  text,
  name,
  fromEnd = false,
  label,
  className,
}: {
  text: string;
  name?: string;
  fromEnd?: boolean;
  label?: string;
  className?: string;
}) {
  const node = useRef<HTMLPreElement>(null);
  const atEnd = useRef(true);
  useLayoutEffect(() => {
    if (fromEnd && atEnd.current && node.current) node.current.scrollTop = node.current.scrollHeight;
  }, [fromEnd, text]);
  return (
    <pre
      ref={node}
      className={cn(box, className)}
      tabIndex={0}
      {...(label && { role: "region", "aria-label": label })}
      onScroll={({ currentTarget: { scrollHeight, scrollTop, clientHeight } }) => {
        atEnd.current = scrollHeight - scrollTop - clientHeight < 32;
      }}
    >
      <Painted code={text} name={name} />
    </pre>
  );
}

/** One line of code. What does not fit goes on a little further in than it
    starts, so that it is not taken for a line of its own. */
function CodeLine({ line }: { line: Token[] }) {
  const [space = ""] = line[0]?.text.match(/^[ \t]*/) ?? [];
  const deep = Math.min(DEEP, space.replaceAll("\t", "    ").length);
  return (
    <code className="hangs" style={{ "--in": `${deep}ch` } as CSSProperties}>
      <Tokens line={line} />
    </code>
  );
}

export const SIDES = { "+": "added", "-": "removed", " ": "" };

/** The lines of one part of a file called `name`, each as `show` has it. */
export function Lines({
  lines,
  name,
  show,
}: {
  lines: Line[];
  name: string;
  show: (line: Line, code: ReactNode, at: number) => ReactNode;
}) {
  const paint = usePaint(name);
  const codes = useMemo(() => {
    // Its two sides are read as one each, so that a comment over several lines
    // is one.
    const all = new Map<Line, Token[]>();
    for (const other of ["+", "-"]) {
      const side = lines.filter(({ sign }) => sign !== other);
      const text = side.map(({ text }) => text).join("\n");
      const tokens = painted(text, name, paint);
      for (const [at, line] of side.entries()) all.set(line, tokens[at] ?? []);
    }
    return new Map([...all].map(([line, tokens], at) => [line, <CodeLine key={at} line={tokens} />]));
  }, [lines, name, paint]);
  return lines.map((line, at) => show(line, codes.get(line), at));
}

/** An agent's patch, each file under what is done to it. */
export function Patch({ patch, className }: { patch: string; className?: string }) {
  const parts = useMemo(() => patched(patch), [patch]);
  return (
    <div className={cn(box, "px-0", className)} tabIndex={0}>
      {parts.map((part, at) => {
        if (part.is === "file") {
          return (
            <p key={at} className="px-3.5 pt-0.5 pb-1.5 font-sans text-small text-quiet not-first:pt-3">
              {part.does} <b className="font-semibold text-ink">{part.path}</b>
            </p>
          );
        }
        if (part.is === "gap") {
          return (
            <p key={at} className="px-3.5 py-1 text-quiet">
              {part.about}
            </p>
          );
        }
        return (
          <Lines
            key={at}
            lines={part.lines}
            name={part.path}
            show={({ sign }, code, at) => (
              <div key={at} className={cn("grid grid-cols-[1.6rem_minmax(0,1fr)]", SIDES[sign])}>
                <span className="sign text-center">{sign.replace("-", "−")}</span>
                {code}
              </div>
            )}
          />
        );
      })}
    </div>
  );
}
