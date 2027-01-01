// The list of runs, those that need the user first.

import { Clock, FolderGit2, Folder as FolderSign, Plus, Search, SlidersHorizontal } from "lucide-react";
import { type ReactNode, useEffect, useRef, useState } from "react";
import { choose } from "../begin.ts";
import { Face } from "../crew.tsx";
import { isWide } from "../device.ts";
import { automations, folders, projects } from "../known.ts";
import { fits, parted, runsOf, summed, used } from "../list.ts";
import { leads, place } from "../route.ts";
import { minute, owner, readAll, runs } from "../runs.ts";
import { SettingsSheet } from "../settings.tsx";
import { useStore } from "../store.ts";
import { Button, Round } from "../ui/button.tsx";
import { Search as SearchField } from "../ui/choice.tsx";
import { show } from "../ui/sheet.tsx";
import { cn } from "../ui/style.ts";
import type { Project, Run } from "../wire.ts";
import { AutomationsSheet } from "./automations.tsx";
import { Hint } from "./hint.tsx";
import { About } from "./project.tsx";
import { RunRow } from "./row.tsx";

/** Beside one that is open, another takes its place. */
const isInstead = () => isWide() && !!place.get().run;

/** What the user looks for: some words, and in which folder. */
type Finding = { words: string; folder: string | null };

export function Home() {
  const all = useStore(runs);
  const { place: mac, user } = useStore(owner);
  const some = used(useStore(projects).now?.projects ?? [], all);
  const [chosen, setChosen] = useState<string | null>(null);
  const [finding, find] = useState<Finding | null>(null);
  const project = some.find(({ id }) => id === chosen) ?? null;
  const mine = project ? runsOf(project, all) : [...all.values()];
  const title = project?.name ?? (user ? `${user} on ${mac}` : mac);

  // The title is small at the top once the large one is out of view.
  const list = useRef<HTMLDivElement>(null);
  const large = useRef<HTMLHeadingElement>(null);
  const [isScrolled, setScrolled] = useState(false);
  useEffect(() => {
    if (!large.current) return setScrolled(false);
    const seen = new IntersectionObserver(([now]) => setScrolled(!now?.isIntersecting), {
      root: list.current,
      rootMargin: "-48px 0px 0px",
    });
    seen.observe(large.current);
    return () => seen.disconnect();
  }, [finding === null]);

  /** Show the runs of the project `id`, or all if it is `null`. */
  function pick(id: string | null) {
    setChosen(id);
    list.current?.scrollTo({ top: 0 });
  }

  const found = finding
    ? mine.filter((run) => (finding.folder === null || run.project === finding.folder) && fits(run, finding.words))
    : mine;
  return (
    <>
      <header className="bar" role={finding ? "search" : undefined}>
        {finding ? (
          <>
            <SearchField
              autoFocus
              className="flex-1 bg-press"
              label="Search runs"
              placeholder="Name, folder or what it said"
              value={finding.words}
              change={(words) => find({ ...finding, words })}
              leave={() => find(null)}
            />
            <Button look="plain" className="min-h-10.5 px-1.5 text-base text-ink" onClick={() => find(null)}>
              Cancel
            </Button>
          </>
        ) : (
          <>
            <b
              aria-hidden="true"
              className={cn(
                "min-w-0 flex-1 truncate pl-2 font-round font-semibold transition-opacity duration-200",
                !isScrolled && "opacity-0",
              )}
            >
              {title}
            </b>
            {all.size > 0 && (
              <Round aria-label="Search runs" onClick={() => find({ words: "", folder: null })}>
                <Search />
              </Round>
            )}
            <Round aria-label="Settings" onClick={() => show(<SettingsSheet />)}>
              <SlidersHorizontal />
            </Round>
          </>
        )}
      </header>
      <div ref={list} className="scroll">
        {finding ? (
          <Folders all={mine} finding={finding} find={find} />
        ) : (
          <>
            <div className="px-5 pt-1 pb-4">
              <h1 ref={large} className="text-large font-bold tracking-tight wrap-anywhere">
                {title}
              </h1>
              {all.size > 0 && (
                <p role="status" className="pt-1.5 text-soft">
                  {summed(mine)}
                </p>
              )}
            </div>
            <Chips projects={some} chosen={project?.id ?? null} pick={pick} />
            {project ? <About project={project} /> : <Hint />}
          </>
        )}
        <List all={found} project={finding ? null : project} />
        {!all.size && <None />}
        {all.size > 0 && !found.length && (
          <div className="grid justify-items-center gap-2 px-8 py-12 text-center text-quiet">
            <p>No run fits that.</p>
            <Button look="plain" className="text-ink" onClick={() => find(null)}>
              Show all runs
            </Button>
          </div>
        )}
      </div>
      <Begin project={project} />
    </>
  );
}

/** What runs again by itself, and what they are part of. */
function Chips({
  projects,
  chosen,
  pick,
}: {
  projects: Project[];
  chosen: string | null;
  pick: (id: string | null) => void;
}) {
  const planned = useStore(automations).now?.automations ?? [];
  const failed = planned.filter(({ problem }) => problem).length;
  if (!planned.length && !projects.length) return null;
  return (
    <div role="group" aria-label="Automations and projects" className="scrolls-by flex gap-2 px-4 pb-5">
      {planned.length > 0 && (
        <Button look="chip" onClick={() => show(<AutomationsSheet />)}>
          <Clock />
          Automations
          {failed > 0 && <span className="text-bad">{failed} failed</span>}
        </Button>
      )}
      {projects.map(({ id, name }) => (
        <Chosen key={id} is={id === chosen} act={(on) => pick(on ? id : null)}>
          <FolderGit2 />
          <span className="truncate">{name}</span>
        </Chosen>
      ))}
    </div>
  );
}

/** A chip that is on or off. */
const Chosen = ({ is, act, children }: { is: boolean; act: (on: boolean) => void; children: ReactNode }) => (
  <Button
    look="chip"
    aria-pressed={is}
    onClick={() => act(!is)}
    className={cn(is && "bg-ink text-ground hover:bg-soft [&>.lucide]:text-ground")}
  >
    {children}
  </Button>
);

/** The folders to find some in, if there are several. */
function Folders({ all, finding, find }: { all: Run[]; finding: Finding; find: (now: Finding) => void }) {
  const names = [...new Set(all.map(({ project }) => project))].filter(Boolean);
  if (names.length < 2) return <div className="h-2" />;
  return (
    <div role="group" aria-label="Folder" className="scrolls-by flex gap-2 px-4 pt-1 pb-4">
      {names.map((name) => (
        <Chosen key={name} is={finding.folder === name} act={(on) => find({ ...finding, folder: on ? name : null })}>
          <FolderSign />
          <span className="truncate">{name}</span>
        </Chosen>
      ))}
    </div>
  );
}

function List({ all, project }: { all: Run[]; project: Project | null }) {
  const time = useStore(minute);
  const { run: open } = useStore(place);
  return (
    // By this it is found out whether a run is in view.
    <div id="list" className="pb-32">
      {parted(all, time, project).map(([name, some]) => {
        const needs = name === "Needs you";
        return (
          <section
            key={name}
            className={cn("mb-4 px-2", needs && "mx-3 mb-6 rounded-[1.65rem] bg-asks px-0 pt-1.5 pb-1.5")}
          >
            <header className={cn("flex min-h-10 items-center justify-between", needs ? "px-4" : "px-3")}>
              <h2 className={cn("text-[1.05rem]", needs && "text-need")}>{name}</h2>
              {name === "Unread" && (
                <Button look="plain" onClick={readAll}>
                  Mark all read
                </Button>
              )}
            </header>
            <ul>
              {some.map((run) => (
                <RunRow
                  key={run.id}
                  run={run}
                  time={time}
                  isOpen={run.id === open}
                  isInstead={isInstead}
                  within={!!project}
                />
              ))}
            </ul>
          </section>
        );
      })}
    </div>
  );
}

const None = () => (
  <div className="grid justify-items-center gap-3 px-8 pt-14 text-center text-balance text-quiet">
    <Face mood="greets" className="size-16" />
    <h2 className="pt-1 text-title text-ink">No runs yet</h2>
    <p>Say below what should get done, and your Mac gets to work on it.</p>
  </div>
);

/** Leads to a new run, in the folder of the `project` that is shown. */
function Begin({ project }: { project: Project | null }) {
  const { href, onClick } = leads("#/new", isInstead);
  const { run: open } = useStore(place);
  return (
    <div className="dock typing:hidden">
      <a
        href={href}
        aria-current={open === "new" ? "page" : undefined}
        onClick={(event) => {
          const known = folders.get().now?.folders ?? [];
          const folder = project?.folders.find((one) => known.some(({ path }) => path === one)) ?? project?.folders[0];
          if (folder) choose({ folder, copy: undefined });
          onClick(event);
        }}
        className="flex h-13 items-center rounded-full bg-raised pr-1.5 pl-5 text-quiet no-underline shadow-float inset-ring inset-ring-ink/9 transition-[scale] duration-150 hover:bg-press press:scale-98"
      >
        <span className="flex-1 truncate">What should get done?</span>
        <span className="grid size-10 flex-none place-items-center rounded-full bg-ink text-ground">
          <Plus className="stroke-[2.3]" />
        </span>
      </a>
    </div>
  );
}
