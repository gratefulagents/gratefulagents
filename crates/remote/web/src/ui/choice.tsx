// The lines of a sheet.

import { Slider } from "@base-ui/react/slider";
import { Switch } from "@base-ui/react/switch";
import { Check, ChevronRight, Pencil, Search as SearchSign } from "lucide-react";
import { type ComponentProps, type ReactNode, useEffect, useId, useRef, useState } from "react";
import { told } from "../net.ts";
import { cn } from "./style.ts";
import { Problem } from "./text.tsx";

/** Lines that belong together, under a `title` if they have one. */
export const Group = ({
  title,
  className,
  children,
}: {
  title?: ReactNode;
  className?: string;
  children?: ReactNode;
}) => (
  <section className={className}>
    {title && <h3 className="pb-1 text-small text-quiet">{title}</h3>}
    {children}
  </section>
);

const line =
  "-mx-2 flex min-h-13 w-[calc(100%+1rem)] items-center gap-3.5 rounded-2xl px-2 py-1.5 text-left no-underline hover:bg-press press:bg-press focus-visible:-outline-offset-2 [&>.lucide]:text-quiet";

const Words = ({ name, about }: { name: ReactNode; about?: ReactNode }) => (
  <span className="min-w-0 flex-1 leading-[1.3] wrap-anywhere">
    {name}
    {about && <small className="block pt-0.5 text-tiny text-quiet">{about}</small>}
  </span>
);

type Line = { sign?: ReactNode; name: ReactNode; about?: ReactNode; danger?: boolean };

/** A line that does something. One of several to choose from is `chosen` or
    not, and one that `leads` on opens another sheet. */
export function Choice({
  sign,
  name,
  about,
  chosen,
  leads = false,
  danger = false,
  className,
  children,
  ...props
}: Line & Omit<ComponentProps<"button">, keyof Line> & { chosen?: boolean; leads?: boolean }) {
  return (
    <button
      type="button"
      aria-pressed={chosen}
      className={cn(line, danger && "text-bad [&>.lucide]:text-bad", className)}
      {...props}
    >
      {sign}
      <Words name={name} about={about} />
      {children}
      {chosen && <Check className="text-blue! stroke-[2.4]" />}
      {leads && <ChevronRight className="size-4" />}
    </button>
  );
}

/** One that opens `href` beside this. */
export const LinkChoice = ({ sign, name, about, href }: Line & { href: string }) => (
  <a className={line} href={href} target="_blank" rel="noopener noreferrer">
    {sign}
    <Words name={name} about={about} />
  </a>
);

/** A line that is on or off. */
export const Toggle = ({
  name,
  about,
  on,
  disabled,
  act,
}: {
  name: string;
  about?: string;
  on: boolean;
  disabled?: boolean;
  act: (on: boolean) => void;
}) => (
  <label className="flex min-h-13 items-center gap-3.5 py-1.5">
    <Words name={name} about={about} />
    <Switch.Root
      checked={on}
      disabled={disabled}
      onCheckedChange={act}
      className="relative h-7.75 w-12.75 flex-none cursor-pointer rounded-full bg-edge transition-colors duration-200 data-checked:bg-good data-disabled:opacity-50"
    >
      <Switch.Thumb className="absolute top-0.5 left-0.5 size-6.75 rounded-full bg-white shadow-float transition-[translate] duration-200 ease-glide data-checked:translate-x-5" />
    </Switch.Root>
  </label>
);

const field =
  "flex min-h-11.5 items-center gap-2.5 rounded-2xl bg-press px-3.5 py-1 focus-within:outline-2 focus-within:outline-blue";

/** A field to write in, with `label` above what is written. */
export function Field({ label, className, children }: { label?: string; className?: string; children: ReactNode }) {
  return (
    <label className={cn(field, label && "flex-col items-stretch gap-0.5 pt-2 pb-2.5", className)}>
      {label && <span className="text-tiny text-quiet">{label}</span>}
      {children}
    </label>
  );
}

/** A field to find something with. `leave` hears that the user is through. */
export const Search = ({
  label,
  placeholder = label,
  value,
  change,
  leave,
  autoFocus,
  className,
}: {
  label: string;
  placeholder?: string;
  value: string;
  change: (words: string) => void;
  leave?: () => void;
  autoFocus?: boolean;
  className?: string;
}) => (
  <Field className={className}>
    <SearchSign className="text-quiet" />
    <input
      type="search"
      aria-label={label}
      placeholder={placeholder}
      autoComplete="off"
      autoCapitalize="off"
      enterKeyHint="search"
      autoFocus={autoFocus}
      className="outline-none"
      value={value}
      onChange={({ target }) => change(target.value)}
      onKeyDown={(event) => {
        if (event.key === "Escape") leave?.();
        // What is found is there already. This puts the keyboard away.
        if (event.key === "Enter") event.currentTarget.blur();
      }}
    />
  </Field>
);

/** A field that grows with what is written in it. */
export function Area({ className, ...props }: ComponentProps<"textarea">) {
  const box = useRef<HTMLTextAreaElement>(null);
  useEffect(() => grow(box.current), [props.value]);
  return <textarea ref={box} rows={1} className={cn("outline-none", className)} {...props} />;
}

/** Make room for what is written in `box`. */
export function grow(box: HTMLTextAreaElement | null) {
  if (!box) return;
  box.style.height = "auto";
  box.style.height = `${box.scrollHeight}px`;
}

/** A field with the `name` of something, or `usual` for how it is called without
    one of its own. `act` takes what the user makes of it. */
export function Rename({
  name,
  usual,
  act,
}: {
  name: string;
  usual?: string;
  act: (name: string) => Promise<unknown>;
}) {
  const [written, write] = useState(name);
  const [wrong, setWrong] = useState("");
  useEffect(() => write(name), [name]);
  async function save() {
    const now = written.trim();
    if (now === name) return write(name);
    // Without another to fall back on it keeps the one it has.
    if (!now && usual === undefined) return write(name);
    setWrong("");
    try {
      await act(now);
    } catch (error) {
      setWrong(told(error));
    }
  }
  return (
    <>
      <Field>
        <Area
          aria-label="Name"
          autoComplete="off"
          enterKeyHint="done"
          placeholder={usual}
          value={written}
          onChange={({ target }) => write(target.value)}
          onBlur={save}
          onKeyDown={(event) => {
            if (event.key !== "Enter") return;
            event.preventDefault();
            event.currentTarget.blur();
          }}
        />
        <Pencil className="size-4 text-quiet" />
      </Field>
      <Problem>{wrong}</Problem>
    </>
  );
}

/** A line to slide along, with a stop for each of `names`. `at` is where it is,
    and `act` hears where it was let go. */
export function Slide({
  label,
  names,
  at,
  act,
}: {
  label: string;
  names: string[];
  at: number;
  act: (at: number) => void;
}) {
  const [held, hold] = useState(at);
  const id = useId();
  useEffect(() => hold(at), [at]);
  return (
    <Slider.Root
      value={held}
      max={names.length - 1}
      thumbAlignment="edge"
      onValueChange={(now) => hold(now)}
      onValueCommitted={(now) => act(now)}
      aria-labelledby={id}
      className="grid gap-2"
      data-base-ui-swipe-ignore
    >
      <p className="flex justify-between">
        <span id={id} className="text-quiet">
          {label}
        </span>
        <b className="font-round font-semibold">{names[held]}</b>
      </p>
      <Slider.Control className="flex touch-none items-center">
        <Slider.Track className="relative h-9 w-full rounded-full bg-press">
          {/* As far as the thumb reaches, too. */}
          <Slider.Indicator className="box-content rounded-full bg-blue/45 pr-4.5" />
          <span
            className="pointer-events-none absolute inset-0 flex items-center justify-between px-4"
            aria-hidden="true"
          >
            {names.map((name) => (
              <i key={name} className="size-1.25 rounded-full bg-ink/40" />
            ))}
          </span>
          <Slider.Thumb
            getAriaValueText={(_, now) => names[now] ?? ""}
            className="size-9 rounded-full border-4 border-transparent bg-ink bg-clip-padding outline-offset-0 has-focus-visible:outline-2 has-focus-visible:outline-blue"
          />
        </Slider.Track>
      </Slider.Control>
    </Slider.Root>
  );
}
