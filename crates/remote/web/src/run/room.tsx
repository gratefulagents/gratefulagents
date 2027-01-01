// Room for a conversation, over whose end lies what is at the bottom. What is
// in view stays where it is, unless that is the end: then that does.

import { ArrowDown } from "lucide-react";
import { type MouseEvent, type ReactNode, useEffect, useLayoutEffect, useRef, useState } from "react";
import { flushSync } from "react-dom";
import { isStill } from "../device.ts";
import { Round, Turning } from "../ui/button.tsx";
import { cn } from "../ui/style.ts";
import { Rows } from "./rows.tsx";
import { useScene, useTalk } from "./scene.tsx";

/** How far from the end still counts as there. */
const NEAR = 32;

/** Shows the rows, with `after` below them and `dock` at the bottom. */
export function Room({ after, dock }: { after?: ReactNode; dock: ReactNode }) {
  const conversation = useScene();
  const first = useTalk((talk) => talk.first);
  const gone = useTalk((talk) => talk.gone);
  const talk = useRef<HTMLDivElement>(null);
  const list = useRef<HTMLDivElement>(null);
  const earlier = useRef<HTMLDivElement>(null);
  const bottom = useRef<HTMLDivElement>(null);
  /** Whether what comes next is to be in view, and how far down that was last. */
  const atEnd = useRef(true);
  const was = useRef(0);
  const [isAway, setAway] = useState(false);

  function toEnd() {
    const { current: node } = talk;
    if (!node) return;
    node.scrollTop = node.scrollHeight;
    was.current = node.scrollTop;
    atEnd.current = true;
    setAway(false);
  }

  const isAtEnd = (node: HTMLElement) => node.scrollHeight - node.scrollTop - node.clientHeight < NEAR;

  function scrolled() {
    const { current: node } = talk;
    if (!node) return;
    // That more came below is no way from the end. Going up is.
    if (isAtEnd(node)) atEnd.current = true;
    else if (node.scrollTop < was.current) atEnd.current = false;
    was.current = node.scrollTop;
    setAway(!atEnd.current);
  }

  /** Do `change`, and leave what is in view where it is. */
  function hold(change: () => void) {
    const { current: node } = talk;
    const isFirst = conversation.talk.get().first === null;
    if (!node || !list.current) return change();
    /** Where the reading starts, below what lies over the conversation. */
    const top = node.getBoundingClientRect().top + Number.parseFloat(getComputedStyle(node).paddingTop);
    if (atEnd.current) {
      flushSync(change);
      toEnd();
      if (isFirst && conversation.talk.get().run?.unread) toAnswer(node, top);
      return;
    }
    const held = [...list.current.children].filter((row) => row.getBoundingClientRect().bottom > top);
    const were = held.map((row) => row.getBoundingClientRect().top);
    flushSync(change);
    const at = held.findIndex((row) => row.isConnected);
    const [row, before] = [held[at], were[at]];
    if (row && before !== undefined) node.scrollTop += row.getBoundingClientRect().top - before;
  }

  /** Show an answer that is new to the user from its start. */
  function toAnswer(node: HTMLElement, top: number) {
    if (conversation.talk.get().rows.at(-1)?.row.is !== "reply") return;
    const above = (list.current?.lastElementChild?.getBoundingClientRect().top ?? top) - top;
    if (above >= 0) return;
    node.scrollTop += above;
    atEnd.current = false;
    setAway(true);
  }

  // biome-ignore lint/correctness/useExhaustiveDependencies: it uses only what stays the same
  useLayoutEffect(() => conversation.holds(hold), [conversation]);

  // Images come later, the keyboard takes room, and what is at the bottom grows.
  // biome-ignore lint/correctness/useExhaustiveDependencies: it uses only what stays the same
  useEffect(() => {
    const resized = new ResizeObserver(() => {
      talk.current?.parentElement?.style.setProperty("--dock", `${bottom.current?.offsetHeight}px`);
      if (atEnd.current) toEnd();
      else scrolled();
    });
    for (const { current: node } of [talk, bottom]) if (node) resized.observe(node);
    if (talk.current?.firstElementChild) resized.observe(talk.current.firstElementChild);
    return () => resized.disconnect();
  }, []);

  // More comes as the user gets near the start of what is here.
  useEffect(() => {
    if (!first || !earlier.current) return;
    const near = new IntersectionObserver(([seen]) => seen?.isIntersecting && conversation.earlier(), {
      root: talk.current,
      rootMargin: "600px 0px 0px",
    });
    near.observe(earlier.current);
    return () => near.disconnect();
  }, [first, conversation]);

  /** What the user opens stays where they tapped it. */
  function tapped({ target }: MouseEvent) {
    if (target instanceof Element && target.closest("[aria-expanded]")) atEnd.current = false;
  }

  return (
    <>
      <div ref={talk} className="scroll talk" onScroll={scrolled} onClickCapture={tapped}>
        <div className="mx-auto max-w-[46rem] px-4.5 pt-1 wide:px-5">
          {!!first && (
            <div ref={earlier} className="flex items-center justify-center gap-2 pt-2 pb-4 text-small text-quiet">
              <Turning />
              Earlier messages
            </div>
          )}
          {gone && <p className="py-2 text-small text-quiet">{gone}</p>}
          {first === null && !gone && (
            <p className="comes-late flex items-center justify-center gap-2 pt-2 text-small text-quiet">
              <Turning />
              Loading
            </p>
          )}
          <div ref={list}>
            <Rows />
          </div>
          {after}
        </div>
      </div>
      <div ref={bottom} className="dock">
        <Round
          aria-label="Go to the latest"
          onClick={() => {
            const { current: node } = talk;
            node?.scrollTo({ top: node.scrollHeight, behavior: isStill() ? "auto" : "smooth" });
          }}
          className={cn(
            "absolute! right-[calc(env(safe-area-inset-right)+0.75rem)] bottom-[calc(100%-1.1rem)] transition-[opacity,scale] duration-200",
            !isAway && "pointer-events-none scale-75 opacity-0",
          )}
          inert={!isAway}
        >
          <ArrowDown />
        </Round>
        <div className="mx-auto max-w-[46rem]">{dock}</div>
      </div>
    </>
  );
}
