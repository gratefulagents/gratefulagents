// The box at the bottom: what the user writes, with images and what they said
// about a run's changes.

import { ArrowUp, ChevronDown, MessageSquareText, Plus, Square, X } from "lucide-react";
import { type ReactNode, type SubmitEvent, useEffect, useLayoutEffect, useRef, useState } from "react";
import { hasKeys } from "../device.ts";
import { type Chosen, models, thinking } from "../known.ts";
import { told } from "../net.ts";
import { go } from "../route.ts";
import { useStore } from "../store.ts";
import { Button, Turning } from "../ui/button.tsx";
import { grow } from "../ui/choice.tsx";
import { show } from "../ui/sheet.tsx";
import { cn } from "../ui/style.ts";
import { Problem } from "../ui/text.tsx";
import { many } from "../words.ts";
import { addImages, draftOf, leaveOut, type Picture, write, wrong } from "../writing.ts";
import { ModelSheet } from "./model.tsx";

type Props = {
  /** What it writes to, as `writing.ts` has it. */
  to: string;
  /** What to write. */
  asks: string;
  /** Whether that can be sent. */
  ready?: boolean;
  /** Whether it is at work, which the button then can stop. */
  works?: boolean;
  send: () => Promise<void>;
  stop?: () => Promise<unknown>;
  /** What it thinks with, and what hears that this is to be another. */
  chosen?: Chosen;
  choose?: (what: Chosen) => void;
  /** When that applies, if not at once. */
  whenChosen?: string;
  /** Whether what is on its way stays in the box until it is there. */
  stays?: boolean;
  /** Whether the user is to write in it as it comes up. */
  focus?: boolean;
};

export function Compose(props: Props) {
  const { to, asks, ready = true, works = false, send, stop, chosen, choose, whenChosen, stays = false, focus } = props;
  const { text, images, comments, sends, calm, problem } = useStore(draftOf(to));
  const [isStopping, setStopping] = useState(false);
  const box = useRef<HTMLTextAreaElement>(null);
  const locked = sends && stays;

  useLayoutEffect(() => grow(box.current), [text]);
  useEffect(() => {
    const resized = () => grow(box.current);
    addEventListener("resize", resized);
    return () => removeEventListener("resize", resized);
  }, []);
  // At once, as a phone brings up its keyboard only for what is focused by the
  // tap itself.
  useLayoutEffect(() => {
    if (focus) box.current?.focus({ preventScroll: true });
  }, [focus]);
  useEffect(() => {
    if (!works) setStopping(false);
  }, [works]);

  const isWritten = !!text.trim() || images.length > 0 || comments.length > 0;
  const stops = !isWritten && !sends && works && !!stop;
  const can = stops ? !isStopping : isWritten && ready && images.every(({ data }) => data);

  async function halt() {
    setStopping(true);
    wrong(to, "");
    try {
      await stop?.();
    } catch (error) {
      setStopping(false);
      wrong(to, told(error));
    }
  }

  function submit(event?: SubmitEvent) {
    event?.preventDefault();
    if (!can || sends || calm) return;
    if (stops) void halt();
    else void send();
  }

  const Sign = sends ? Turning : stops ? Square : ArrowUp;
  return (
    <>
      <Problem className="px-2 pb-2">{problem}</Problem>
      <form
        onSubmit={submit}
        className="grid grid-cols-[auto_minmax(0,1fr)_auto] items-center gap-x-1 rounded-[1.65rem] bg-raised p-1.5 inset-ring inset-ring-ink/9"
      >
        {(images.length > 0 || comments.length > 0) && (
          <div className="scrolls-by col-span-full flex gap-2.5 px-1.5 pt-2 pb-1">
            {images.map((image) => (
              <Thumb key={image.key} image={image} drop={locked ? undefined : () => leaveOut(to, image.key)} />
            ))}
            {comments.length > 0 && (
              <span className="flex flex-none items-center self-center rounded-full bg-press">
                <Button look="chip" className="bg-transparent pr-1 inset-ring-0" onClick={() => go(`#/${to}/changes`)}>
                  <MessageSquareText />
                  {many(comments.length, "comment")}
                </Button>
                <Drop label={`Remove ${many(comments.length, "comment")}`} act={() => write(to, { comments: [] })} />
              </span>
            )}
          </div>
        )}
        <textarea
          ref={box}
          rows={1}
          value={text}
          placeholder={asks}
          aria-label={asks}
          readOnly={locked}
          onChange={({ target }) => write(to, { text: target.value })}
          onPaste={(event) => {
            const files = [...event.clipboardData.files].filter(({ type }) => type.startsWith("image/"));
            if (!files.length || !choose) return;
            event.preventDefault();
            void addImages(to, files);
          }}
          onKeyDown={(event) => {
            // On a phone, Return starts a new line. The button is right there.
            const isSend = (hasKeys() && !event.shiftKey) || event.metaKey || event.ctrlKey;
            if (event.key !== "Enter" || event.nativeEvent.isComposing || !isSend) return;
            event.preventDefault();
            // It never stops the run, which is only what the button does.
            if (!stops) submit();
          }}
          className={cn(
            "max-h-[min(13rem,34dvh)] px-3 leading-[1.4] outline-none",
            choose ? "col-span-full pt-2 pb-1.5" : "col-span-2 py-2",
          )}
        />
        {choose ? (
          <>
            <Add to={to} hidden={locked} />
            {chosen && <Thinks chosen={chosen} choose={choose} when={whenChosen} disabled={locked} />}
          </>
        ) : null}
        <button
          type="submit"
          aria-label={stops ? "Stop" : "Send"}
          disabled={!can || sends || calm}
          className="col-start-3 grid size-10 place-items-center self-end rounded-full bg-ink text-ground transition-[scale,background-color,color] duration-150 hover:bg-soft disabled:bg-press disabled:text-quiet press:scale-94"
        >
          <Sign
            key={sends ? "sends" : stops ? "stops" : "send"}
            className={cn("pops stroke-[2.3]", stops && "size-4 fill-current")}
          />
        </button>
      </form>
    </>
  );
}

/** Lets the user add images. */
const Add = ({ to, hidden }: { to: string; hidden: boolean }) => (
  <label
    hidden={hidden}
    className="relative grid size-10 place-items-center rounded-full text-soft hover:bg-press has-focus-visible:outline-2 has-focus-visible:outline-blue"
  >
    <Plus className="size-6" />
    <input
      type="file"
      accept="image/*"
      multiple
      aria-label="Add images"
      className="absolute inset-0 cursor-pointer opacity-0"
      onChange={({ target }) => {
        void addImages(to, [...(target.files ?? [])]);
        // The same one can be chosen again.
        target.value = "";
      }}
    />
  </label>
);

/** What it thinks with, which opens what there is to choose from. */
function Thinks({
  chosen,
  choose,
  when,
  disabled,
}: {
  chosen: Chosen;
  choose: (what: Chosen) => void;
  when?: string;
  disabled: boolean;
}) {
  const { model, level, levels } = thinking(chosen, useStore(models).now?.models);
  if (!model.id) return null;
  return (
    <button
      type="button"
      disabled={disabled}
      onClick={() => show(<ModelSheet chosen={chosen} choose={choose} when={when} />)}
      className="col-start-2 inline-flex min-h-10 max-w-full items-center gap-1 justify-self-start rounded-full px-2.5 font-round text-small font-medium text-soft hover:bg-press disabled:opacity-50"
    >
      <span className="truncate">
        {model.name} {levels.length > 0 && <span className="text-quiet">{level.name}</span>}
      </span>
      <ChevronDown className="size-3.5 text-quiet" />
    </button>
  );
}

function Thumb({ image: { shown }, drop }: { image: Picture; drop?: () => void }) {
  const place = useRef<HTMLSpanElement>(null);
  useLayoutEffect(() => {
    if (shown) place.current?.replaceChildren(shown);
  }, [shown]);
  return (
    <span className="relative flex-none">
      <span
        ref={place}
        className="grid size-17 place-items-center overflow-hidden rounded-2xl bg-press [&>canvas]:size-full"
      >
        {!shown && <Turning className="text-quiet" />}
      </span>
      {drop && <Drop label="Remove this image" act={drop} className="absolute -top-2.5 -right-2.5" />}
    </span>
  );
}

const Drop = ({ label, act, className }: { label: string; act: () => void; className?: string }): ReactNode => (
  <button type="button" aria-label={label} onClick={act} className={cn("grid size-9 place-items-center", className)}>
    <X className="size-5 rounded-full bg-ink stroke-3 p-1 text-ground" />
  </button>
);
