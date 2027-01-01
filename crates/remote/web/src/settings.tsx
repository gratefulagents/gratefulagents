// What the user can set on this device, and how much is used of what their Mac
// is signed in to.

import { Meter } from "@base-ui/react/meter";
import { Bell, Unplug } from "lucide-react";
import { useEffect, useState } from "react";
import { wants } from "./banners.tsx";
import { bell, canNotify, sendOne, turn } from "./bell.ts";
import { lock } from "./connection.ts";
import { device } from "./device.ts";
import { canInstall, HowToInstall } from "./home/hint.tsx";
import { get, now, tell, told } from "./net.ts";
import { owner } from "./runs.ts";
import { useStore } from "./store.ts";
import { Button, Turning } from "./ui/button.tsx";
import { Choice, Group, Toggle } from "./ui/choice.tsx";
import { FormSheet, Sheet, show } from "./ui/sheet.tsx";
import { cn } from "./ui/style.ts";
import { Problem, Quiet } from "./ui/text.tsx";
import type { Plan } from "./wire.ts";
import { comes } from "./words.ts";

type Wants = ReturnType<typeof wants.get>;

export function SettingsSheet() {
  const { on, why } = useStore(bell);
  const wanted = useStore(wants);
  const { place } = useStore(owner);
  return (
    <Sheet title="Settings">
      {canNotify() ? (
        <Choice
          sign={<Bell />}
          name="Notifications"
          about={on ? heard(wanted) : why ? "Something is in the way" : "Off"}
          leads
          onClick={() => show(<BellSheet />)}
        />
      ) : (
        <Quiet>{canInstall() ? <HowToInstall /> : "This browser shows no notifications from here."}</Quiet>
      )}
      <Usage />
      <Group title={`This ${device()}`}>
        <Choice
          sign={<Unplug />}
          name="Disconnect"
          about={`It is connected to ${place}`}
          danger
          onClick={() => show(<LeaveSheet />)}
        />
      </Group>
    </Sheet>
  );
}

/** What the user hears of their runs here. */
function heard({ asks, done, failed }: Wants) {
  const when = [asks && "needs your answer", done && "is done", failed && "fails"].filter(Boolean);
  const last = when.pop();
  if (!last) return "On, but for nothing";
  return `When a run ${when.length ? `${when.join(", ")} or ${last}` : last}`;
}

const LeaveSheet = () => (
  <FormSheet
    title={`Disconnect this ${device()}?`}
    label="Disconnect"
    danger
    act={async () => {
      await tell("/remote/leave");
      lock();
    }}
  >
    <Quiet>It then sees none of your runs. To connect it again, scan a new code in the settings on your Mac.</Quiet>
  </FormSheet>
);

// Notifications.

type Kind = "done" | "asks" | "failed";

/** What each kind says, with what the run says to it and without. */
const SAMPLES: Record<Kind, [string, string, string]> = {
  done: ["Fix the login form", "Done.", "It kept an old session, and now asks anew once that is over."],
  asks: ["Ship the new release", "Needs your answer.", "Wants to run make deploy"],
  failed: ["Update the packages", "Failed.", "No internet connection. Send a message to go on."],
};
const KINDS: [Kind, string][] = [
  ["asks", "Needs your answer"],
  ["done", "Is done"],
  ["failed", "Fails or stops by itself"],
];

/** Whether there are any, about what, and what they say. */
function BellSheet() {
  const { on, busy, known, why } = useStore(bell);
  const wanted = useStore(wants);
  const [shown, setShown] = useState<Kind>(() => KINDS.find(([kind]) => wanted[kind])?.[0] ?? "done");
  const [sends, setSends] = useState(false);
  const [sent, setSent] = useState("");
  const [wrong, setWrong] = useState("");
  const [name, what, more] = SAMPLES[shown];

  async function send() {
    setSends(true);
    setSent("");
    setWrong("");
    try {
      await sendOne();
      setSent(
        `On its way. If nothing shows up, check that no Focus is on, and look at Notifications in this ${device()}’s Settings.`,
      );
    } catch (error) {
      setWrong(told(error));
    }
    setSends(false);
  }

  return (
    <Sheet title="Notifications">
      <div className="rounded-[1.65rem] bg-ground p-3">
        <div className="grid grid-cols-[auto_minmax(0,1fr)_auto] items-center gap-x-3 rounded-[1.25rem] bg-raised px-3.5 py-3 shadow-float">
          <img src="/icon.png" alt="" className="row-span-2 size-9.5 rounded-[0.6rem]" />
          <b className="truncate text-[0.95rem] font-semibold">{name}</b>
          <span className="text-tiny text-quiet">now</span>
          <p className="col-span-2 line-clamp-2 text-small">{wanted.says ? `${what} ${more}` : what}</p>
        </div>
      </div>
      <Toggle name="Notifications" about="Also while this is closed" on={on} disabled={busy || !known} act={turn} />
      <Problem>{why || wrong}</Problem>
      {on && (
        <>
          <Group title="When a run">
            {KINDS.map(([kind, words]) => (
              <Toggle
                key={kind}
                name={words}
                on={wanted[kind]}
                act={(on) => {
                  wants.set({ ...wants.get(), [kind]: on });
                  if (on) setShown(kind);
                }}
              />
            ))}
          </Group>
          <Toggle
            name="Show what it says"
            about="Its answer, what it wants to do or why it failed"
            on={wanted.says}
            act={(says) => wants.set({ ...wants.get(), says })}
          />
          <Quiet>Only this {device()} can open what your Mac sends. It may show it while it is locked.</Quiet>
          <Button look="soft" busy={sends} onClick={send} className="justify-self-start">
            {!sends && <Bell className="size-4" />}
            Send me one now
          </Button>
          <div role="status" className="empty:hidden">
            {sent && <Quiet>{sent}</Quiet>}
          </div>
        </>
      )}
    </Sheet>
  );
}

// Subscriptions.

function Usage() {
  const [plans, setPlans] = useState<Plan[] | null>(null);
  const [wrong, setWrong] = useState("");
  useEffect(() => {
    get<{ plans: Plan[] }>("/remote/usage", 30_000).then(
      ({ plans }) => setPlans(plans),
      (error) => setWrong(told(error)),
    );
  }, []);
  return (
    <Group title="Subscriptions" className="grid gap-3">
      {!plans && !wrong && (
        <p className="flex items-center gap-2 text-small text-quiet">
          <Turning className="size-4" />
          Reading how much is used
        </p>
      )}
      <Problem>{wrong}</Problem>
      {plans?.length === 0 && <Quiet>Your Mac is signed in to none.</Quiet>}
      {plans?.map((plan) => (
        <PlanCard key={plan.name} {...plan} />
      ))}
    </Group>
  );
}

/** How much is used of one. */
function PlanCard({ name, windows, reached, credits, problem }: Plan) {
  const isKnown = windows.length > 0 || reached || credits || problem;
  return (
    <section className="grid gap-3 rounded-[1.25rem] bg-press px-4 py-3.5">
      <h4>{name}</h4>
      {windows.map(({ name, used, resets_at }) => (
        <Meter.Root
          key={name}
          value={Math.round(used)}
          className="grid grid-cols-[1fr_auto] gap-x-3 gap-y-1.5 text-small"
        >
          <Meter.Label className="text-soft">{name}</Meter.Label>
          <Meter.Value className="font-round font-semibold tabular-nums">{(value) => `${value} used`}</Meter.Value>
          <Meter.Track className="col-span-full h-2 overflow-hidden rounded-full bg-ink/10">
            <Meter.Indicator
              className={cn(
                "rounded-full transition-[width] duration-500 ease-glide",
                used >= 90 ? "bg-bad" : "bg-blue",
              )}
            />
          </Meter.Track>
          {resets_at && (
            <span className="col-span-full text-tiny text-quiet">Starts over {comes(resets_at, now())}</span>
          )}
        </Meter.Root>
      ))}
      <Problem>{reached}</Problem>
      {credits && <Quiet>{credits}</Quiet>}
      <Problem>{problem}</Problem>
      {!isKnown && <Quiet>Usage limits aren’t available here.</Quiet>}
    </section>
  );
}
