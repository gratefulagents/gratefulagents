// What comes up over the page: from the bottom on a phone, where a thumb is,
// and in the middle of a larger screen. One can open another, which then lies
// over it.

import { Drawer } from "@base-ui/react/drawer";
import { X } from "lucide-react";
import { createContext, type ReactNode, type SubmitEvent, use, useLayoutEffect, useRef, useState } from "react";
import { flushSync } from "react-dom";
import { Caught } from "../caught.tsx";
import { told } from "../net.ts";
import { onLeave } from "../route.ts";
import { store, useStore } from "../store.ts";
import { Button, Round } from "./button.tsx";
import { Problem } from "./text.tsx";

/** One that is `isOver` is on its way out. `under` is the one it lies over, or
    0 for the page. */
type Open = { id: number; under: number; body: ReactNode; isOver: boolean };

const sheets = store<Open[]>([]);
let last = 0;

/** Show `body`, which is a [`Sheet`], until the user is done with it. */
export function show(body: ReactNode) {
  const id = ++last;
  const under = sheets.get().findLast(({ isOver }) => !isOver)?.id ?? 0;
  // At once, as a phone brings up its keyboard only for what is focused by the
  // tap itself.
  flushSync(() => sheets.set([...sheets.get(), { id, under, body, isOver: false }]));
}

/** Close the sheet `id`, and what lies over it. */
const close = (id: number) => sheets.set(sheets.get().map((one) => (one.id < id ? one : { ...one, isOver: true })));
/** Forget the sheet `id`, and what lay over it. */
function drop(id: number) {
  const left = new Set([0]);
  sheets.set(sheets.get().filter((one) => one.id !== id && left.has(one.under) && left.add(one.id)));
}

export const closeSheets = () => close(0);
onLeave(closeSheets);

/** Whether anything lies over the page. */
export const isCovered = () => sheets.get().some(({ isOver }) => !isOver);
export const followSheets = sheets.follow;

const Closes = createContext(() => {});
/** What closes the sheet this is in. */
export const useClose = () => use(Closes);

/** Those that lie over the sheet `under`, or over the page. */
export const Sheets = ({ under = 0 }: { under?: number }) =>
  useStore(sheets)
    .filter((one) => one.under === under)
    .map((one) => <Shown key={one.id} {...one} />);

function Shown({ id, body, isOver }: Open) {
  // It comes in only if it was not there at first.
  const [isThere, setThere] = useState(false);
  useLayoutEffect(() => setThere(true), []);
  const popup = useRef<HTMLDivElement>(null);
  return (
    <Drawer.Root
      open={isThere && !isOver}
      onOpenChange={(open) => !open && close(id)}
      onOpenChangeComplete={(open) => !open && drop(id)}
    >
      <Drawer.Portal>
        <Drawer.Backdrop className="shade" />
        <Drawer.Viewport className="sheets">
          <Drawer.Popup
            ref={popup}
            className="sheet"
            // Not its first button, which would bring up a ring. What is to be
            // written in has the focus by now.
            initialFocus={() => (popup.current?.contains(document.activeElement) ? false : popup.current)}
          >
            <Closes value={() => close(id)}>
              <Caught>{body}</Caught>
            </Closes>
            <Sheets under={id} />
          </Drawer.Popup>
        </Drawer.Viewport>
      </Drawer.Portal>
    </Drawer.Root>
  );
}

/** What a sheet called `title` has inside, and `foot` below what scrolls. */
export function Sheet({
  title,
  lead,
  foot,
  children,
}: {
  title: string;
  lead?: ReactNode;
  foot?: ReactNode;
  children?: ReactNode;
}) {
  return (
    <Drawer.Content className="flex min-h-0 flex-col">
      <div className="handle mx-auto mt-2 h-1.25 w-9 flex-none rounded-full bg-edge wide:hidden" />
      <header className="flex flex-none items-center gap-3 pt-2 pr-3.5 pb-2.5 pl-5 wide:pt-4">
        {lead}
        <Drawer.Title className="flex-1 text-title wrap-anywhere">{title}</Drawer.Title>
        <Drawer.Close
          render={<Round className="size-8.5 bg-press text-soft inset-ring-0 [&>.lucide]:size-[1.1rem]" />}
          aria-label="Close"
        >
          <X />
        </Drawer.Close>
      </header>
      <div className="grid min-h-0 grid-cols-[minmax(0,1fr)] gap-4 overflow-y-auto overscroll-contain px-5 pt-1 pb-(--sheet-foot)">
        {children}
      </div>
      {foot && <div className="flex-none border-t border-line px-5 pt-3.5 pb-(--sheet-foot)">{foot}</div>}
    </Drawer.Content>
  );
}

/** A sheet with a form that does `act` once the user says so by the button
    called `label`. It stays, and says why, if that fails. */
export function FormSheet({
  title,
  label,
  danger = false,
  ready = true,
  act,
  children,
}: {
  title: string;
  label: string;
  danger?: boolean;
  /** Whether there is enough to do it with. */
  ready?: boolean;
  act: () => unknown;
  children?: ReactNode;
}) {
  const close = useClose();
  const [busy, setBusy] = useState(false);
  const [wrong, setWrong] = useState("");
  async function submit(event: SubmitEvent) {
    event.preventDefault();
    if (busy) return;
    setBusy(true);
    setWrong("");
    try {
      await act();
      close();
    } catch (error) {
      setWrong(told(error));
      setBusy(false);
    }
  }
  return (
    <Sheet title={title}>
      <form onSubmit={submit} className="grid grid-cols-[minmax(0,1fr)] gap-3">
        {children}
        <Problem>{wrong}</Problem>
        <Button type="submit" big look={danger ? "danger" : "main"} busy={busy} disabled={!ready} className="mt-1">
          {label}
        </Button>
      </form>
    </Sheet>
  );
}
