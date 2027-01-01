// Before there is anything to show: connecting, and letting this device in.

import { type ReactNode, type SubmitEvent, useState } from "react";
import { codeIn, connect, type Door, door, lock, start } from "./connection.ts";
import { Face, type Mood } from "./crew.tsx";
import { device } from "./device.ts";
import { useStore } from "./store.ts";
import { Button } from "./ui/button.tsx";
import { Field } from "./ui/choice.tsx";
import { cn } from "./ui/style.ts";
import { Problem } from "./ui/text.tsx";

const MOODS: Record<Door["is"], Mood> = { connecting: "works", open: "works", away: "out", locked: "greets" };

export function DoorScreen() {
  const now = useStore(door);
  const isLocked = now.is === "locked";
  return (
    <main
      className={cn(
        "mx-auto grid w-full max-w-108 flex-1 content-start justify-items-start gap-4 overflow-y-auto px-7 pt-[calc(env(safe-area-inset-top)+13dvh)] pb-[calc(env(safe-area-inset-bottom)+2rem)]",
        // Most of the time it is over before anyone could read that.
        now.is === "connecting" && "comes-late",
      )}
    >
      <Face key={now.is} mood={MOODS[now.is]} className="-ml-2 size-20" />
      <h1 className="text-large font-bold tracking-tight">
        {isLocked ? `Connect this ${device()}` : now.is === "away" ? "Not connected" : "Connecting"}
      </h1>
      {now.is === "away" && (
        <>
          <p className="text-pretty text-soft">{now.why}</p>
          <Button big className="mt-2" onClick={start}>
            Try again
          </Button>
        </>
      )}
      {isLocked && (
        <>
          <ol className="grid gap-3.5 pt-1 text-pretty text-soft [&_b]:font-semibold [&_b]:text-ink">
            <Step nth={1}>On your Mac, open gratefulagents.</Step>
            <Step nth={2}>
              Go to <b>Settings</b>, then <b>Remote</b>, and choose <b>Connect a device</b>.
            </Step>
            <Step nth={3}>Scan the code there with this device’s camera.</Step>
          </ol>
          <Paste why={now.why} />
        </>
      )}
    </main>
  );
}

const Step = ({ nth, children }: { nth: number; children: ReactNode }) => (
  <li className="grid grid-cols-[1.75rem_1fr] items-baseline gap-3">
    <span className="grid size-7 place-items-center rounded-full bg-raised font-round text-small font-bold text-blue">
      {nth}
    </span>
    <span>{children}</span>
  </li>
);

/** A link that was copied does as well as the code. */
function Paste({ why }: { why?: string }) {
  const [link, write] = useState("");
  function submit(event: SubmitEvent) {
    event.preventDefault();
    const code = codeIn(link);
    write("");
    if (code) void connect(code);
    else lock("That is not a link from Settings, Remote. Copy it there and paste it here.");
  }
  return (
    <form onSubmit={submit} className="grid w-full gap-2.5 pt-3">
      <Problem>{why}</Problem>
      <Field label="Or paste the link from there">
        <input
          type="text"
          inputMode="url"
          placeholder="https://"
          autoComplete="off"
          autoCapitalize="off"
          spellCheck={false}
          className="outline-none"
          value={link}
          onChange={({ target }) => write(target.value)}
        />
      </Field>
      <Button type="submit" big disabled={!link.trim()}>
        Connect
      </Button>
    </form>
  );
}
