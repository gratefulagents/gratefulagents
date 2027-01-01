import { Check } from "lucide-react";
import { Turning } from "../ui/button.tsx";
import { Sheet } from "../ui/sheet.tsx";
import { cn } from "../ui/style.ts";
import { Unseen } from "../ui/text.tsx";
import type { Step } from "../wire.ts";
import { useTalk } from "./scene.tsx";

export const doneOf = (plan: Step[]) => plan.filter(({ status }) => status === "completed").length;

/** The steps the agent goes by. */
export const PlanSheet = () => (
  <Sheet title="Plan">
    <Steps plan={useTalk((talk) => talk.plan)} className="gap-3.5 pb-1" />
  </Sheet>
);

export const Steps = ({ plan, className }: { plan: Step[]; className?: string }) => (
  <ol className={cn("grid", className)}>
    {plan.map(({ step, status }, at) => (
      <li
        key={at}
        className={cn(
          "grid grid-cols-[1.4rem_1fr] gap-3 text-quiet",
          status === "in_progress" && "font-semibold text-ink",
          status === "completed" && "text-soft",
        )}
      >
        <span className="grid h-[1.45em] place-items-center text-blue">
          {status === "completed" && <Check className="stroke-[2.4]" />}
          {status === "in_progress" && <Turning className="stroke-[2.4]" />}
          {status === "pending" && <i className="size-3.5 rounded-full border-2 border-edge" />}
        </span>
        <span className="wrap-anywhere">
          {status === "completed" && <Unseen>Done: </Unseen>}
          {status === "in_progress" && <Unseen>Doing now: </Unseen>}
          {step}
        </span>
      </li>
    ))}
  </ol>
);
