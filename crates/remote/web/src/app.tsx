// Which screen is shown, and what comes up over it.

import { CSPProvider } from "@base-ui/react/csp-provider";
import { type ReactNode, useEffect, useLayoutEffect, useState } from "react";
import { Banners } from "./banners.tsx";
import { tidy } from "./bell.ts";
import { Caught } from "./caught.tsx";
import { type Changes, changesOf } from "./changes.ts";
import { door } from "./connection.ts";
import { type Conversation, converse } from "./converse.ts";
import { Face } from "./crew.tsx";
import { useWide, useWidest } from "./device.ts";
import { DoorScreen } from "./door.tsx";
import { Home } from "./home/home.tsx";
import { NewRun } from "./new.tsx";
import { reach } from "./reach.ts";
import { place } from "./route.ts";
import { ChangesScreen } from "./run/changes.tsx";
import { RunScreen } from "./run/run.tsx";
import { Scene } from "./run/scene.tsx";
import { SubagentScreen } from "./run/subagent.tsx";
import { Viewer } from "./run/viewer.tsx";
import { useStore } from "./store.ts";
import { covered } from "./there.ts";
import { Sheets } from "./ui/sheet.tsx";

export const App = () => (
  // The page's policy allows no styles but those of its own file.
  <CSPProvider disableStyleElements>
    <Caught>
      <Inside />
      <Banners />
    </Caught>
  </CSPProvider>
);

function Inside() {
  if (useStore(door).is !== "open") return <DoorScreen />;
  return (
    <>
      <Reach />
      <Screens />
      <Sheets />
      <Viewer />
    </>
  );
}

/** What is wrong while the Mac cannot be reached. */
function Reach() {
  const why = useStore(reach);
  return (
    <div role="status">
      {why && (
        <p className="flex items-center gap-3 bg-raised px-5 pt-[calc(env(safe-area-inset-top)+0.6rem)] pb-2.5 text-small text-pretty text-soft">
          <Face mood="out" className="size-7" />
          {why}
        </p>
      )}
    </div>
  );
}

/** How long a screen takes to move out of view, and a little more. */
const LEAVES = 500;

/** What a screen shows of what has some id, for as long as it is in view, and
    how many there were before. */
type Shown<T> = { id: string | null; nth: number; it: T | null };

/** Make what a screen shows by `make` once another `id` is open. As none is any
    more, that stays until it is out of view. */
function useShown<T>(id: string | null, make: () => T): Shown<T> {
  const [shown, show] = useState<Shown<T>>({ id: null, nth: 0, it: null });
  useEffect(() => {
    if (id !== null) return;
    const left = setTimeout(() => show((now) => (now.id === null && now.it ? { ...now, it: null } : now)), LEAVES);
    return () => clearTimeout(left);
  }, [id]);
  if (id === shown.id) return shown;
  const now = id === null ? { ...shown, id } : { id, nth: shown.nth + 1, it: make() };
  show(now);
  return now;
}

type Run = { conversation: Conversation; changes: Changes };
type Beside = { run: Run; subagent: Conversation | null };

function Screens() {
  const { run, changes, subagent, tapped } = useStore(place);
  const isWide = useWide();
  // What lies beneath another changes with the room there is.
  useWidest();
  const under = covered();
  const isNew = run === "new";

  const main = useShown<Run | "new">(run, () =>
    isNew || !run ? "new" : { conversation: converse(run), changes: changesOf(run) },
  );
  const of = main.it === "new" ? null : main.it;
  const what = of && (changes ? "changes" : subagent);
  const beside = useShown<Beside | null>(run && what ? `${run} ${what}` : null, () =>
    of && run ? { run: of, subagent: subagent ? converse(run, subagent) : null } : null,
  );

  // For who has the page read out: this is another screen.
  useLayoutEffect(() => {
    const title = what ? "beside-title" : run && !isNew ? "run-title" : null;
    if (title) document.getElementById(title)?.focus({ preventScroll: true });
    void tidy();
  }, [run, isNew, what]);

  return (
    <div
      className="screens"
      // The phone's own way back moves the screens itself, and it brings up its
      // keyboard only in one that is there at once.
      data-still={!tapped || isNew || undefined}
      data-beside={!!what || undefined}
    >
      <nav aria-label="Runs" className="screen list" data-under={!!run || undefined} inert={under.list}>
        <Caught>
          <Home />
        </Caught>
      </nav>
      <main
        aria-labelledby={run ? "run-title" : undefined}
        className="screen main comes"
        data-open={!!run || undefined}
        data-under={!!what || undefined}
        inert={under.run}
      >
        {isWide && !run ? (
          <Unchosen />
        ) : (
          <Caught key={main.nth}>
            {main.it === "new" ? (
              <NewRun />
            ) : (
              main.it && (
                <Followed it={main.it.conversation} isOpen={!!run}>
                  <RunScreen changes={main.it.changes} />
                </Followed>
              )
            )}
          </Caught>
        )}
      </main>
      <section
        aria-labelledby={what ? "beside-title" : undefined}
        className="screen beside comes"
        data-open={!!what || undefined}
        inert={under.beside}
      >
        <Caught key={beside.nth}>
          {beside.it &&
            (beside.it.subagent ? (
              <Followed it={beside.it.subagent} isOpen={!!what}>
                <SubagentScreen />
              </Followed>
            ) : (
              <Scene value={beside.it.run.conversation}>
                <ChangesScreen changes={beside.it.run.changes} />
              </Scene>
            ))}
        </Caught>
      </section>
    </div>
  );
}

/** `children` are about the conversation `it`, which is followed while it is
    open. */
function Followed({ it, isOpen, children }: { it: Conversation; isOpen: boolean; children: ReactNode }) {
  useEffect(() => (isOpen ? it.start() : undefined), [it, isOpen]);
  return <Scene value={it}>{children}</Scene>;
}

const Unchosen = () => (
  <div className="grid h-full place-content-center justify-items-center gap-3 text-quiet">
    <Face mood="rests" className="size-16" />
    <p>Choose a run to follow it here.</p>
  </div>
);
