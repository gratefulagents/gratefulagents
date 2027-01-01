// What a run changed, file by file, what the user says about it, and how it
// gets into their history and to others.

import { FileCode2, List } from "lucide-react";
import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { flushSync } from "react-dom";
import { type Changes, summed } from "../changes.ts";
import { Face } from "../crew.tsx";
import { type Line, opened } from "../diff.ts";
import { useStore } from "../store.ts";
import { Round } from "../ui/button.tsx";
import { Choice } from "../ui/choice.tsx";
import { Sheet, useClose } from "../ui/sheet.tsx";
import type { ChangedFile, Comment } from "../wire.ts";
import { many, named } from "../words.ts";
import { draftOf } from "../writing.ts";
import { BackToRun, Bar } from "./bar.tsx";
import { FileSection } from "./file.tsx";
import { Counted } from "./pills.tsx";
import { useScene, useShow } from "./scene.tsx";
import { Standing } from "./standing.tsx";

/** The lines of a file that the user wants to say something about. */
export type Picked = { file: ChangedFile; lines: Line[]; from: number; to: number };

const NONE: Comment[] = [];

export function ChangesScreen({ changes }: { changes: Changes }) {
  const { id } = useScene();
  const show = useShow();
  const { files, why, shipping } = useStore(changes.changed);
  const { comments } = useStore(draftOf(id));
  const list = useRef<HTMLDivElement>(null);

  useEffect(() => {
    changes.shows(true);
    void changes.read();
    return () => changes.shows(false);
  }, [changes]);

  // What is open stays so as they change.
  const [opens, setOpens] = useState<ReadonlyMap<string, boolean>>(new Map());
  const now = opened(files ?? [], opens);
  if (now !== opens) setOpens(now);
  const toggle = useCallback((path: string) => setOpens((opens) => new Map(opens).set(path, !opens.get(path))), []);

  /** Do `change`, and leave the file that is in view where it is. */
  useLayoutEffect(() =>
    changes.holds((change) => {
      const { current: node } = list;
      if (!node) return change();
      const top = node.getBoundingClientRect().top + Number.parseFloat(getComputedStyle(node).paddingTop);
      const seen = [...node.children].find((one) => one.getBoundingClientRect().bottom > top);
      const was = seen?.getBoundingClientRect().top;
      flushSync(change);
      if (seen?.isConnected && was !== undefined && node.scrollTop) {
        node.scrollTop += seen.getBoundingClientRect().top - was;
      }
    }),
  );

  const [chosen, choose] = useState<Picked | null>(null);
  // A file that changed has other lines.
  const picked = chosen && files?.includes(chosen.file) ? chosen : null;
  /** Choose the line at `at` of a file, or all up to it if one is already. */
  const pick = useCallback((file: ChangedFile, lines: Line[], at: number) => {
    choose((now) => {
      if (now?.file !== file) return { file, lines, from: at, to: at };
      return now.from === at && now.to === at ? null : { ...now, to: at };
    });
  }, []);

  const about = useMemo(() => {
    const all = new Map<string, Comment[]>();
    for (const comment of comments) all.set(comment.path, [...(all.get(comment.path) ?? []), comment]);
    return all;
  }, [comments]);

  function visit(path: string) {
    flushSync(() => setOpens((opens) => new Map(opens).set(path, true)));
    list.current?.querySelector(`[data-path="${CSS.escape(path)}"]`)?.scrollIntoView();
  }

  return (
    <>
      <Bar
        back={<BackToRun id={id} />}
        id="beside-title"
        title="Changes"
        about={
          files &&
          files.length > 0 && (
            <span className="flex gap-2">
              {many(files.length, "file")}
              <Counted lines={summed(files)} />
            </span>
          )
        }
      >
        {files && files.length > 1 && (
          <Round aria-label="Go to a file" onClick={() => show(<FilesSheet files={files} visit={visit} />)}>
            <List />
          </Round>
        )}
      </Bar>
      <div ref={list} className="scroll changes">
        {files?.map((file, nth) => (
          <FileSection
            key={file.path}
            file={file}
            nth={nth}
            isOpen={!!now.get(file.path)}
            toggle={toggle}
            picked={picked?.file === file ? picked : null}
            pick={pick}
            comments={about.get(file.path) ?? NONE}
            again={changes.read}
          />
        ))}
        {!files?.length && (
          <div className="grid h-full place-content-center justify-items-center gap-3 px-8 pb-24 text-center text-balance text-quiet">
            <Face mood={why ? "out" : files ? "rests" : "works"} className="size-14" />
            <p>{why || (files ? "Nothing has changed since the run started." : "Reading what changed")}</p>
          </div>
        )}
      </div>
      <Standing changes={changes} shipping={shipping} picked={picked} clear={() => choose(null)} />
    </>
  );
}

function FilesSheet({ files, visit }: { files: ChangedFile[]; visit: (path: string) => void }) {
  const close = useClose();
  return (
    <Sheet title="Changed files">
      <div>
        {files.map(({ path, lines }) => {
          const [name, folder] = named(path);
          return (
            <Choice
              key={path}
              sign={<FileCode2 />}
              name={name}
              about={folder}
              onClick={() => {
                close();
                visit(path);
              }}
            >
              <span className="flex gap-1.5 font-round text-small font-semibold">
                {lines && <Counted lines={lines} />}
              </span>
            </Choice>
          );
        })}
      </div>
    </Sheet>
  );
}
