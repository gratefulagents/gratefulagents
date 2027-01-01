import { cva, type VariantProps } from "class-variance-authority";
import { LoaderCircle } from "lucide-react";
import type { AnchorHTMLAttributes, ComponentProps } from "react";
import { cn } from "./style.ts";

const button = cva(
  "inline-flex flex-none items-center justify-center gap-2 font-round font-semibold whitespace-nowrap no-underline transition-[scale,background-color] duration-150 disabled:opacity-50",
  {
    variants: {
      look: {
        main: "min-h-10.5 rounded-full bg-ink px-4.5 text-ground hover:bg-soft press:scale-96",
        soft: "min-h-10.5 rounded-full bg-ink/10 px-4.5 hover:bg-ink/15 press:scale-96",
        danger: "min-h-10.5 rounded-full bg-bad px-4.5 text-ground press:scale-96",
        /** Only its words. */
        plain: "min-h-8 text-small text-quiet hover:text-ink",
        chip: "min-h-9 max-w-64 gap-1.5 rounded-full bg-raised px-3.5 text-small inset-ring inset-ring-ink/7 hover:bg-press press:scale-96 focus-visible:-outline-offset-2 [&>.lucide]:size-[1.05rem] [&>.lucide]:text-quiet",
      },
      big: { true: "min-h-12", false: "" },
    },
    defaultVariants: { look: "main", big: false },
  },
);

type Looks = VariantProps<typeof button> & { className?: string };

/** What is tapped to do something. While it is `busy` it turns, and does no
    more. */
export function Button({
  look,
  big,
  busy = false,
  disabled = false,
  className,
  children,
  ...props
}: ComponentProps<"button"> & Looks & { busy?: boolean }) {
  return (
    <button type="button" className={cn(button({ look, big }), className)} disabled={busy || disabled} {...props}>
      {busy && <Turning />}
      {children}
    </button>
  );
}

/** A link that looks like one, and opens beside this. */
export const Leads = ({ look, big, className, ...props }: AnchorHTMLAttributes<HTMLAnchorElement> & Looks) => (
  <a className={cn(button({ look, big }), className)} target="_blank" rel="noopener noreferrer" {...props} />
);

/** A round one with a sign, over what runs beneath. */
export const Round = ({ className, ...props }: ComponentProps<"button">) => (
  <button type="button" className={cn(round, className)} {...props} />
);
export const round =
  "relative grid size-10.5 flex-none place-items-center rounded-full bg-raised/82 inset-ring inset-ring-ink/7 backdrop-blur-lg backdrop-saturate-150 transition-[scale,background-color] duration-150 hover:bg-press press:scale-94 [&>.lucide]:size-[1.35rem]";

export const Turning = ({ className }: { className?: string }) => (
  <LoaderCircle className={cn("animate-turn", className)} />
);
