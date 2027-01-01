// The box a new run is written in, with what it will work on and with.

import { Check, ChevronDown, Copy, Folder, FolderX } from "lucide-react";
import { useEffect, useState } from "react";
import { choose, start, wish } from "./begin.ts";
import { checks } from "./connection.ts";
import { Face } from "./crew.tsx";
import { hasKeys } from "./device.ts";
import { folders, models, projects } from "./known.ts";
import { planned, where } from "./planned.ts";
import { place } from "./route.ts";
import { BackToRuns, Bar } from "./run/bar.tsx";
import { Compose } from "./run/compose.tsx";
import { Pills } from "./run/pills.tsx";
import { useStore } from "./store.ts";
import { Button } from "./ui/button.tsx";
import { Choice, Search } from "./ui/choice.tsx";
import { Sheet, show, useClose } from "./ui/sheet.tsx";
import { Problem, Quiet } from "./ui/text.tsx";
import type { Folder as Place } from "./wire.ts";
import { draftOf } from "./writing.ts";

/** From how many folders on they can be searched. */
const MANY = 8;

export function NewRun() {
  const wished = useStore(wish);
  const { now, problem } = useStore(folders);
  const offered = useStore(models);
  const mine = useStore(projects);
  const { sends } = useStore(draftOf("new"));
  const [focus] = useState(() => place.get().tapped || hasKeys());
  const all = now?.folders ?? [];
  const plan = planned(wished, all, offered.now, mine.now?.projects ?? null);
  const { folder, gone, copy, model, effort } = plan;

  useEffect(() => {
    const learn = () => {
      void models.learn();
      void folders.learn();
    };
    learn();
    void projects.learn();
    return checks.follow(learn);
  }, []);

  const starting = copy ? `Making a copy of ${folder?.name}` : "Starting";
  const wrong = offered.problem || problem || (!folder && mine.problem);
  return (
    <>
      <Bar back={<BackToRuns id="new" />} id="run-title" title="New run" />
      <div className="fresh">
        <Face mood={sends ? "works" : "greets"} className="size-16" />
        <p role="status" className="font-round text-[1.45rem] leading-[1.25] font-semibold">
          {sends ? starting : "What should get done?"}
        </p>
        {wrong ? <Problem>{wrong}</Problem> : <Quiet className="max-w-sm text-balance">{where(plan)}</Quiet>}
      </div>
      <div className="dock">
        <div className="mx-auto max-w-[46rem]">
          <Pills>
            {all.length > 0 && (folder || gone) && (
              <Button look="chip" disabled={sends} onClick={() => show(<FolderSheet all={all} chosen={folder} />)}>
                {!folder || folder.path ? <Folder /> : <FolderX />}
                <span className="truncate">{folder?.name ?? "Choose a folder"}</span>
                <ChevronDown className="size-3.5!" />
              </Button>
            )}
            {folder?.copies && (
              <Button
                look="chip"
                aria-pressed={copy}
                disabled={sends}
                onClick={() => choose({ copy: !copy })}
                className={copy ? "bg-ink text-ground hover:bg-soft [&>.lucide]:text-ground" : "text-soft"}
              >
                {copy ? <Check /> : <Copy />}
                Separate copy
              </Button>
            )}
          </Pills>
          <Compose
            to="new"
            asks="Describe a task"
            ready={!!model && !!folder}
            send={start}
            chosen={{ model, effort }}
            choose={choose}
            stays
            focus={focus}
          />
        </div>
      </div>
    </>
  );
}

function FolderSheet({ all, chosen }: { all: Place[]; chosen?: Place }) {
  const close = useClose();
  const [words, find] = useState("");
  const found = all.filter(({ name, path }) => `${name} ${path}`.toLowerCase().includes(words.trim().toLowerCase()));
  return (
    <Sheet title="Where it works">
      {all.length > MANY && <Search label="Find a folder" value={words} change={find} />}
      <div>
        {found.map((folder) => {
          const { name, path, busy } = folder;
          return (
            <Choice
              key={path}
              sign={path ? <Folder /> : <FolderX />}
              name={name}
              about={path ? `${path}${busy ? ", where a run is at work now" : ""}` : "It gets an empty one of its own"}
              chosen={folder === chosen}
              onClick={() => {
                close();
                choose({ folder: path ?? "", copy: undefined });
                // The project it was begun in is gone.
                if (!chosen) choose({ project: undefined });
              }}
            />
          );
        })}
      </div>
      {!found.length && (
        <Quiet>No folder here fits that. Start the first run in it on your Mac, or add it to a project there.</Quiet>
      )}
    </Sheet>
  );
}
