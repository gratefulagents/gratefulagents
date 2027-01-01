// What a project's runs are all told: its brief, what was decided, and what is
// worth knowing.

import { ChevronRight, FileText, Folder, Globe } from "lucide-react";
import { Written } from "../prose.tsx";
import { go, place } from "../route.ts";
import { runs } from "../runs.ts";
import { useStore } from "../store.ts";
import { Button } from "../ui/button.tsx";
import { Group } from "../ui/choice.tsx";
import { Sheet, show } from "../ui/sheet.tsx";
import { Quiet } from "../ui/text.tsx";
import type { Project } from "../wire.ts";
import { many } from "../words.ts";

/** The start of that, above its runs, which opens all of it. */
export function About({ project }: { project: Project }) {
  const { brief, decisions, pins } = project;
  const counts = [
    decisions.length > 0 && many(decisions.length, "decision"),
    pins.length > 0 && many(pins.length, "reference"),
  ].filter(Boolean);
  if (!brief && !counts.length) return null;
  return (
    <button
      type="button"
      onClick={() => show(<ProjectSheet project={project} />)}
      className="mx-3 mb-5 flex w-[calc(100%-1.5rem)] items-center gap-3 rounded-[1.65rem] bg-raised px-4 py-3.5 text-left transition-colors duration-150 hover:bg-press press:bg-press"
    >
      <span className="grid min-w-0 flex-1 gap-1">
        {brief && <span className="line-clamp-2 text-[0.95rem] text-pretty text-soft wrap-anywhere">{brief}</span>}
        {counts.length > 0 && <span className="text-small text-quiet">{counts.join(" and ")}</span>}
      </span>
      <ChevronRight className="size-4 text-quiet" />
    </button>
  );
}

function ProjectSheet({ project: { name, brief, decisions, pins, folders } }: { project: Project }) {
  const all = useStore(runs);
  return (
    <Sheet title={name}>
      {brief && (
        <Group title="Brief">
          <p className="text-pretty wrap-anywhere whitespace-pre-wrap">
            <Written text={brief} />
          </p>
        </Group>
      )}
      {decisions.length > 0 && (
        <Group title="Decisions">
          <ul className="grid grid-cols-[minmax(0,1fr)] gap-2.5 pt-1">
            {decisions.map(({ text, run }, at) => (
              <li key={at} className="rounded-2xl bg-press px-4 py-3 wrap-anywhere">
                <p className="text-pretty whitespace-pre-wrap">
                  <Written text={text} />
                </p>
                {run && all.has(run) && (
                  <Button
                    look="plain"
                    className="max-w-full justify-start gap-1"
                    onClick={() => go(`#/${run}`, !!place.get().run)}
                  >
                    <span className="truncate">{all.get(run)?.title}</span>
                    <ChevronRight className="size-4" />
                  </Button>
                )}
              </li>
            ))}
          </ul>
        </Group>
      )}
      {pins.length > 0 && (
        <Group title="References">
          <ul>
            {pins.map(({ to, name }) => {
              const isPage = /^https?:\/\//.test(to);
              return (
                <li key={to} className="flex min-h-10 items-center gap-3 py-1 [&>.lucide]:text-quiet">
                  {isPage ? <Globe /> : <FileText />}
                  {isPage ? (
                    <a
                      href={to}
                      target="_blank"
                      rel="noopener noreferrer"
                      className="text-blue underline-offset-4 wrap-anywhere hover:underline"
                    >
                      {name ?? to.replace(/^https?:\/\//, "")}
                    </a>
                  ) : (
                    <span className="wrap-anywhere">{name ? `${name}, ${to}` : to}</span>
                  )}
                </li>
              );
            })}
          </ul>
        </Group>
      )}
      {folders.length > 0 && (
        <Group title={folders.length === 1 ? "Folder" : "Folders"}>
          <ul>
            {folders.map((folder) => (
              <li key={folder} className="flex min-h-10 items-center gap-3 py-1 [&>.lucide]:text-quiet">
                <Folder />
                <span className="wrap-anywhere">{folder}</span>
              </li>
            ))}
          </ul>
        </Group>
      )}
      <Quiet>All of its runs are told this. You can change it in the app on your Mac.</Quiet>
    </Sheet>
  );
}
