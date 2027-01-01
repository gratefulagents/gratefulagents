// What is said once above the list: how to get this on the Home Screen, and
// that it can notify.

import { Bell, Share } from "lucide-react";
import { type ReactNode, useState } from "react";
import { bell, decline, isOffered, turn } from "../bell.ts";
import { standalone } from "../device.ts";
import { useStore } from "../store.ts";
import { Button } from "../ui/button.tsx";

/** Only iOS says that this could be there and is not. */
export const canInstall = () => standalone() === false;

export const HowToInstall = () => (
  <>
    To open this like an app and get notifications, tap Share in Safari, then <b>Add to Home Screen</b>. You stay
    connected there.
  </>
);

export function Hint() {
  const now = useStore(bell);
  const [isInstalled, setInstalled] = useState(!!localStorage.getItem("installed"));
  /** What came of turning them on, until the user has read it. */
  const [why, tellWhy] = useState("");

  if (canInstall() && !isInstalled) {
    const done = () => {
      localStorage.setItem("installed", "yes");
      setInstalled(true);
    };
    return (
      <Card sign={<Share />} words={<HowToInstall />}>
        <Button look="soft" onClick={done}>
          Got it
        </Button>
      </Card>
    );
  }
  if (why) {
    return (
      <Card sign={<Bell />} words={why}>
        <Button look="soft" onClick={() => tellWhy("")}>
          OK
        </Button>
      </Card>
    );
  }
  if (!isOffered(now)) return null;
  return (
    <Card sign={<Bell />} words="Hear when a run is done, fails or needs your answer, also while this is closed.">
      <Button look="plain" className="min-h-10.5 px-3 text-base" onClick={decline}>
        Not now
      </Button>
      <Button onClick={() => turn(true).then(() => tellWhy(bell.get().why))}>Turn on</Button>
    </Card>
  );
}

const Card = ({ sign, words, children }: { sign: ReactNode; words: ReactNode; children: ReactNode }) => (
  <aside className="mx-3 mb-5 grid grid-cols-[auto_minmax(0,1fr)] gap-x-3 gap-y-2.5 rounded-[1.65rem] bg-raised p-4 [&>.lucide]:mt-0.5 [&>.lucide]:text-blue">
    {sign}
    <p className="text-[0.95rem] text-pretty text-soft">{words}</p>
    <div className="col-span-full flex justify-end gap-1.5">{children}</div>
  </aside>
);
