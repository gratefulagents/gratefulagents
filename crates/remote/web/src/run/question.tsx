// What a run waits for the user to allow.

import { ChevronDown } from "lucide-react";
import { useEffect, useState } from "react";
import { Patch, Text } from "../code.tsx";
import { at } from "../converse.ts";
import { Face } from "../crew.tsx";
import { namedIn } from "../diff.ts";
import { AWAY, isAway, tell, told } from "../net.ts";
import { asked } from "../talk.ts";
import { Button } from "../ui/button.tsx";
import { cn } from "../ui/style.ts";
import { Problem } from "../ui/text.tsx";
import type { Question } from "../wire.ts";
import { useScene, useTalk } from "./scene.tsx";
import { SlackPreview } from "./slack.tsx";

/** How long a question is there before it can be answered, so that a tap meant
    for what was in its place does not. */
const LOOK = 700;

export function Ask() {
  const question = useTalk(asked);
  // Another one is another card, which is to be looked at anew.
  return question && <Card key={JSON.stringify(question)} {...question} />;
}

function Card({ event, asks, agent, reviewer, warning, here, about, scope, slack, patch, yes, only }: Question) {
  const { id } = useScene();
  const folder = useTalk(({ run }) => run?.folder);
  const [isReady, setReady] = useState(false);
  const [answered, setAnswered] = useState<boolean | null>(null);
  const [wrong, setWrong] = useState("");
  const [isFolded, fold] = useState(false);
  useEffect(() => {
    const look = setTimeout(() => setReady(true), LOOK);
    return () => clearTimeout(look);
  }, []);

  async function answer(yes: boolean) {
    setAnswered(yes);
    setWrong("");
    try {
      // The question goes away once the run has gone on.
      await tell(`${at(id)}/answer`, { event, yes });
    } catch (error) {
      setWrong(isAway(error) ? `${AWAY} If this is still here in a moment, answer again.` : told(error));
      setAnswered(null);
    }
  }

  /** Out of the way of what led to it, for as long as the user reads that. What
      cannot be seen cannot be allowed either. */
  function toggle() {
    // The keyboard has its room, so that goes first.
    const types = document.documentElement.hasAttribute("data-typing");
    if (types && document.activeElement instanceof HTMLElement) document.activeElement.blur();
    fold(!types && !isFolded);
  }

  // A patch of only what is asked for says so itself.
  const names = patch ? namedIn(patch) : [];
  const isSaid = names.length === 1 && names[0] === scope;
  const where = patch && !isSaid ? `These files, for a run in ${folder}:` : `In ${folder}:`;
  const off = !isReady || answered !== null;
  return (
    <section
      aria-label="This run needs your answer"
      className="mb-2 rounded-[1.65rem] bg-asks p-4 inset-ring inset-ring-lit/34"
    >
      <header className="grid grid-cols-[auto_1fr_auto] items-center gap-3">
        <Face mood="asks" />
        <h3 className="leading-[1.3] text-pretty">{asks}</h3>
        <button
          type="button"
          aria-label="What it asks"
          aria-expanded={!isFolded}
          onClick={toggle}
          className="-m-1 grid size-9 place-items-center rounded-full text-quiet"
        >
          <ChevronDown className={cn("transition-[rotate] duration-200 typing:rotate-180", isFolded && "rotate-180")} />
        </button>
      </header>
      {!isFolded && (
        <div className="typing:hidden">
          <div className="-mx-1 mt-3 grid max-h-[min(40dvh,24rem)] grid-cols-[minmax(0,1fr)] gap-2.5 overflow-y-auto overscroll-contain px-1">
            {reviewer && <Says who="Why you’re being asked" what={reviewer} />}
            {agent && <Says who="The agent says" what={agent} />}
            {(here || about) && <p className="text-small text-quiet wrap-anywhere">{about ?? where}</p>}
            {slack ? (
              <SlackPreview message={slack} scope={scope} />
            ) : (
              !isSaid && scope && <Text text={scope} className="max-h-none bg-ground text-ink" />
            )}
            {patch && <Patch patch={patch} className="max-h-none bg-ground text-ink" />}
            {warning && <p className="text-[0.93rem] font-semibold text-pretty">{warning}</p>}
            {only && <p className="text-[0.93rem] font-semibold text-pretty">{only}</p>}
          </div>
          <div className="mt-3.5 grid grid-cols-[repeat(auto-fit,minmax(7.4rem,1fr))] gap-2.5">
            <Button look="soft" big disabled={off} busy={answered === false} onClick={() => answer(false)}>
              Don’t allow
            </Button>
            {!only && (
              <Button big disabled={off} busy={answered === true} onClick={() => answer(true)}>
                {yes}
              </Button>
            )}
          </div>
        </div>
      )}
      <Problem className="pt-2.5">{wrong}</Problem>
    </section>
  );
}

const Says = ({ who, what }: { who: string; what: string }) => (
  <blockquote className="text-[0.93rem] wrap-anywhere">
    <span className="block text-small text-quiet">{who}</span>
    {what}
  </blockquote>
);
