// Undoing the user's last message to a run, and bringing it back.

import { Redo2, Undo2 } from "lucide-react";
import { useEffect, useState } from "react";
import { say } from "../banners.tsx";
import { at } from "../converse.ts";
import { get, tell, told } from "../net.ts";
import { Button } from "../ui/button.tsx";
import { closeSheets, FormSheet } from "../ui/sheet.tsx";
import { Problem, Quiet } from "../ui/text.tsx";
import type { Message, Undoing } from "../wire.ts";
import { draftOf, write, writeAgain } from "../writing.ts";
import { useScene } from "./scene.tsx";

/** How long putting files back may take. */
const LONG = 60_000;

/** What was undone last in each run, which is in its box since. */
const undone = new Map<string, string>();

/** What it would do, and doing it. */
export function UndoSheet() {
  const { id } = useScene();
  const [undoing, setUndoing] = useState<Undoing | null>(null);
  const [wrong, setWrong] = useState("");
  useEffect(() => {
    get<Undoing>(`${at(id)}/undo`, LONG).then(setUndoing, (error) => setWrong(told(error)));
  }, [id]);
  async function undo() {
    const message = await tell<Message>(`${at(id)}/undo`, { from: undoing?.from }, LONG);
    writeAgain(id, message);
    undone.set(id, draftOf(id).get().text);
    // All the way back to where that can be changed.
    closeSheets();
  }
  return (
    <FormSheet title="Undo your last message?" label="Undo it" ready={!!undoing} act={undo}>
      {undoing && <p className="text-soft">{undoing.about}</p>}
      {!undoing && !wrong && <Quiet>Looking at what that would change</Quiet>}
      <Problem>{wrong}</Problem>
    </FormSheet>
  );
}

/** Stands where the turns were that were undone. */
export function Undone() {
  const { id } = useScene();
  const [busy, setBusy] = useState(false);
  const [wrong, setWrong] = useState("");
  async function redo() {
    setBusy(true);
    setWrong("");
    try {
      const { told } = await tell<{ told: string | null }>(`${at(id)}/redo`, {}, LONG);
      // It is in the conversation again.
      if (undone.has(id) && undone.get(id) === draftOf(id).get().text) write(id, { text: "" });
      undone.delete(id);
      if (told) say(told);
    } catch (error) {
      setWrong(told(error));
    }
    setBusy(false);
  }
  return (
    <div className="my-2 rounded-[1.35rem] bg-raised py-2 pr-2.5 pl-4 text-small">
      <div className="flex items-center gap-3">
        <Undo2 className="text-quiet" />
        <p className="flex-1 py-1 text-pretty text-soft">You undid your last message and all that followed it.</p>
        <Button look="soft" busy={busy} onClick={redo} className="min-h-9 px-3.5 text-small">
          {!busy && <Redo2 className="size-4" />}
          Redo
        </Button>
      </div>
      <Problem className="pt-1 pb-1.5">{wrong}</Problem>
    </div>
  );
}
