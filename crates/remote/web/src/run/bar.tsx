// What floats at the top of a run and of what is beside it.

import { ChevronLeft, X } from "lucide-react";
import type { ReactNode } from "react";
import { leave } from "../route.ts";
import { runs } from "../runs.ts";
import { useStore } from "../store.ts";
import { round } from "../ui/button.tsx";
import { cn } from "../ui/style.ts";

/** The way `back`, what this is, and what more there is to it. `act` opens
    that too, as its title is easier to hit. */
export const Bar = ({
  back,
  face,
  id,
  title,
  about,
  act,
  children,
}: {
  back: ReactNode;
  face?: ReactNode;
  /** By which the title has the focus as this opens. */
  id: string;
  title?: ReactNode;
  about?: ReactNode;
  act?: () => void;
  children?: ReactNode;
}) => (
  <header className="bar">
    {back}
    {face}
    <div className={cn("grid min-h-10.5 min-w-0 flex-1 content-center", act && "cursor-pointer")} onClick={act}>
      <h2 id={id} tabIndex={-1} className="truncate leading-[1.25]">
        {title}
      </h2>
      {about && <p className="truncate text-tiny text-quiet">{about}</p>}
    </div>
    {children}
  </header>
);

function Back({
  to,
  label,
  className,
  children,
}: {
  to: string;
  label: string;
  className?: string;
  children: ReactNode;
}) {
  return (
    <a
      href={to}
      aria-label={label}
      className={cn(round, className)}
      onClick={(event) => {
        event.preventDefault();
        leave(to);
      }}
    >
      {children}
    </a>
  );
}

/** The way back to the list from what is about the run `id`, with how many
    others there need the user. */
export function BackToRuns({ id }: { id: string }) {
  const others = [...useStore(runs).values()].filter((run) => run.asks && run.id !== id).length;
  return (
    <Back
      to="#/"
      label={others ? `All runs, ${others} ${others === 1 ? "needs" : "need"} you` : "All runs"}
      className="wide:hidden"
    >
      <ChevronLeft />
      {others > 0 && (
        <b className="absolute -top-1 -right-1 min-w-5 rounded-full bg-lit px-1.5 text-center font-round text-[0.74rem] leading-5 font-bold text-dark">
          {others}
        </b>
      )}
    </Back>
  );
}

/** The way back from what is beside the run `id`, or what closes that where
    both are in view. */
export const BackToRun = ({ id }: { id: string }) => (
  <Back to={`#/${id}`} label="Back to the run">
    <ChevronLeft className="widest:hidden" />
    <X className="hidden widest:block" />
  </Back>
);
