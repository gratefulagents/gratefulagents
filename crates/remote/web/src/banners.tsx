// What the user hears while this is open: a banner for what became of a run
// they do not have before them. The Mac is told what they saw here, and then
// notifies no phone of it.

import { Toast } from "@base-ui/react/toast";
import { useEffect, useState } from "react";
import { at } from "./converse.ts";
import { Face, moodOf } from "./crew.tsx";
import { isNews } from "./list.ts";
import { tell } from "./net.ts";
import { go, place } from "./route.ts";
import { runs, useRun } from "./runs.ts";
import { keep, kept, store } from "./store.ts";
import { isInView, isListed, isThere, isVisible, whenThere } from "./there.ts";
import { followSheets, isCovered } from "./ui/sheet.tsx";
import { cn } from "./ui/style.ts";
import type { News } from "./wire.ts";

/** How long a banner stays once the user is there, and how soon after it came
    it can be tapped, so that a tap meant for what is beneath it gets there. */
const STAYS = 7_000;
const LOOK = 500;

/** What of runs they want to hear on this device: `Wants` in `push.rs`. */
export const wants = store({ asks: true, done: true, failed: true, says: true, ...kept("wants", {}) });
wants.follow(() => keep("wants", wants.get()));

type About = { run?: string };
const toasts = Toast.createToastManager<About>();
/** What takes each away that is about a run. */
const banners = new Map<string, () => void>();
/** What is said once nothing lies over the page any more, by its run. */
const waiting = new Map<string, string>();

/** Tell the user `text`, which is about nothing they could open. */
export const say = (text: string) => void toasts.add({ description: text, timeout: STAYS });

/** Take in what became of some runs just now, each with a text to say it. */
export function takeNews(news: News[]) {
  for (const [id, close] of banners) if (!isNews(runs.get().get(id))) close();
  if (!isVisible()) return;
  for (const { run: id, text } of news) {
    const run = runs.get().get(id);
    const mood = run && moodOf(run);
    const { asks, done, failed } = wants.get();
    if ((mood === "asks" && asks) || (mood === "done" && done) || (mood === "out" && failed)) hear(id, text);
  }
}

function hear(id: string, text: string) {
  // The Mac waits a while for the user to have seen it, if it is shown at all.
  const shows = (seen: boolean) => void tell(`${at(id)}/shown`, { seen }).catch(() => {});
  if (isCovered()) {
    waiting.set(id, text);
    return shows(false);
  }
  if (!isThere()) shows(false);
  // Then the conversation says that they did.
  if (isInView(id)) return;
  if (isListed(id)) whenThere(() => shows(true));
  else show(id, text, () => shows(true));
}

followSheets(() => {
  if (isCovered()) return;
  const all = [...waiting];
  waiting.clear();
  for (const [id, text] of all) if (isNews(runs.get().get(id))) hear(id, text);
});

/** Show a banner about the run `id`, which does `see` once the user is there. */
function show(id: string, text: string, see: () => void) {
  banners.get(id)?.();
  let stays: ReturnType<typeof setTimeout> | undefined;
  const toast = toasts.add({
    description: text,
    timeout: 0,
    data: { run: id },
    onClose() {
      if (banners.get(id) === close) banners.delete(id);
      callOff();
      clearTimeout(stays);
    },
  });
  const close = () => toasts.close(toast);
  banners.set(id, close);
  const callOff = whenThere(() => {
    see();
    stays = setTimeout(close, STAYS);
  });
}

export const Banners = () => (
  <Toast.Provider toastManager={toasts} limit={3}>
    <Toast.Portal>
      <Toast.Viewport className="fixed inset-x-2.5 top-[calc(env(safe-area-inset-top)+0.25rem)] z-10 mx-auto max-w-108 outline-none">
        <All />
      </Toast.Viewport>
    </Toast.Portal>
  </Toast.Provider>
);

const All = () =>
  Toast.useToastManager<About>().toasts.map((toast) => (
    <Toast.Root key={toast.id} toast={toast} swipeDirection="up" className="banner">
      <Banner toast={toast} />
    </Toast.Root>
  ));

function Banner({ toast }: { toast: Toast.Root.ToastObject<About> }) {
  const id = toast.data?.run ?? null;
  const run = useRun(id);
  const [isFresh, setFresh] = useState(true);
  useEffect(() => {
    const look = setTimeout(() => setFresh(false), LOOK);
    return () => clearTimeout(look);
  }, []);
  const words = <Toast.Description className="line-clamp-2 text-[0.93rem] leading-[1.35] text-soft wrap-anywhere" />;
  const looks = cn(
    "grid w-full grid-cols-[auto_minmax(0,1fr)] items-center gap-x-3 px-4 py-3 text-left",
    isFresh && "pointer-events-none",
  );
  if (!id || !run) return <div className={looks}>{words}</div>;
  const visit = () => {
    toasts.close(toast.id);
    go(`#/${id}`, !!place.get().run);
  };
  return (
    <button type="button" onClick={visit} className={cn(looks, "rounded-[inherit]", run.asks && "bg-asks")}>
      <Face mood={moodOf(run)} name={id} className="row-span-2" />
      <Toast.Title className="truncate font-round font-semibold">{run.title}</Toast.Title>
      {words}
    </button>
  );
}
