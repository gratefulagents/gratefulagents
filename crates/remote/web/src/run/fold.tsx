// What opens in place, to show more of what its line says.

import { ChevronRight, CircleAlert } from "lucide-react";
import { type ReactNode, useEffect, useRef, useState } from "react";
import { told } from "../net.ts";
import { Turning } from "../ui/button.tsx";
import { cn } from "../ui/style.ts";
import { useScene } from "./scene.tsx";

/** How long what is asked for may take before that is said. */
const SLOW = 300;

/** A `line` that opens `children`, or what `ask` gets, by the id `name`. */
export function Fold({
  name,
  line,
  ask,
  stamp,
  className,
  inside,
  children,
}: {
  name: string;
  line: ReactNode;
  ask?: () => Promise<ReactNode>;
  /** What it asks for is another once this is. */
  stamp?: string;
  className?: string;
  /** How what it opens is laid out. */
  inside?: string;
  children?: ReactNode;
}) {
  const { opened } = useScene();
  const [isOpen, setOpen] = useState(opened.has(name));
  /** It stays until it is out of view. */
  const [isThere, setThere] = useState(isOpen);
  const [answer, setAnswer] = useState<ReactNode>(null);
  const asks = useRef(ask);
  asks.current = ask;

  useEffect(() => {
    if (!isOpen || !asks.current) return;
    let isOver = false;
    const say = (answer: ReactNode) => !isOver && setAnswer(answer);
    const slow = setTimeout(() => say(<Note sign={<Turning />}>Loading</Note>), SLOW);
    asks
      .current()
      .then(say, (error) => say(<p className="text-bad">{told(error)}</p>))
      .finally(() => clearTimeout(slow));
    return () => {
      isOver = true;
      clearTimeout(slow);
    };
  }, [isOpen, stamp]);

  function toggle() {
    if (isOpen) opened.delete(name);
    else opened.add(name);
    setOpen(!isOpen);
    if (!isOpen) setThere(true);
  }

  const content = ask ? answer : children;
  return (
    <div>
      <button
        type="button"
        aria-expanded={isOpen}
        onClick={toggle}
        className={cn("group flex w-full min-w-0 items-center text-left", className)}
      >
        {line}
      </button>
      <div
        className={cn(
          "grid transition-[grid-template-rows] duration-300 ease-glide",
          isOpen && content ? "grid-rows-[1fr]" : "grid-rows-[0fr]",
        )}
        onTransitionEnd={({ target, currentTarget }) => target === currentTarget && setThere(isOpen)}
      >
        <div className={cn("grid min-h-0 grid-cols-[minmax(0,1fr)] overflow-hidden", inside)}>
          {(isOpen || isThere) && content}
        </div>
      </div>
    </div>
  );
}

/** Says at the end of its line that there is more, and whether that is open. */
export const More = () => (
  <ChevronRight className="-ml-0.5 size-[0.95rem] transition-[rotate] duration-200 group-aria-expanded:rotate-90" />
);

/** What became of something, in a line of its own. */
export const Note = ({
  failed = false,
  sign,
  children,
}: {
  failed?: boolean;
  sign?: ReactNode;
  children: ReactNode;
}) => (
  <p className={cn("flex items-start gap-2 py-2 text-small text-quiet wrap-anywhere", failed && "text-bad")}>
    {failed ? <CircleAlert /> : sign}
    <span>{children}</span>
  </p>
);
