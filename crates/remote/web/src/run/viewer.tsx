// What is looked at over the whole page: an image, or a page an agent made. The
// phone's own way back closes it.

import { Dialog } from "@base-ui/react/dialog";
import { ChevronLeft, X } from "lucide-react";
import { useState } from "react";
import { onLeave, stepBack, stepOver } from "../route.ts";
import { store, useStore } from "../store.ts";
import { Round } from "../ui/button.tsx";

type Viewed = { is: "image" | "page"; src: string; name: string };

const viewed = store<Viewed | null>(null);
onLeave(() => viewed.set(null));

const view = (it: Viewed) => {
  viewed.set(it);
  stepOver();
};
export const showImage = (src: string, name: string) => view({ is: "image", src, name });
/** The Mac cuts such a page off from this one too. */
export const showPage = (name: string, src: string) => view({ is: "page", src, name });

function close() {
  viewed.set(null);
  stepBack();
}

export function Viewer() {
  const now = useStore(viewed);
  // It is there until it is out of view.
  const [last, keep] = useState(now);
  if (now && now !== last) keep(now);
  const it = now ?? last;
  return (
    <Dialog.Root open={!!now} onOpenChange={(open) => !open && close()}>
      <Dialog.Portal>
        <Dialog.Popup className="viewer" initialFocus={false}>
          {it?.is === "image" && (
            <>
              <Dialog.Title className="sr-only">{it.name}</Dialog.Title>
              <button
                type="button"
                className="grid size-full place-items-center bg-black/92"
                onClick={close}
                aria-label="Close"
              >
                <img src={it.src} alt={it.name} className="max-h-full max-w-full object-contain" />
              </button>
              <Dialog.Close
                render={
                  <Round className="absolute top-[calc(env(safe-area-inset-top)+0.5rem)] right-3 bg-white/15 text-white" />
                }
                aria-label="Close"
              >
                <X />
              </Dialog.Close>
            </>
          )}
          {it?.is === "page" && (
            <div className="flex size-full flex-col bg-ground">
              <header className="flex items-center gap-2.5 px-3 pt-[calc(env(safe-area-inset-top)+0.5rem)] pb-2">
                <Dialog.Close render={<Round />} aria-label="Back to the run">
                  <ChevronLeft />
                </Dialog.Close>
                <Dialog.Title className="truncate">{it.name}</Dialog.Title>
              </header>
              {/* Behind one that sets no colour it is as in any window. */}
              <iframe
                title={it.name}
                src={it.src}
                sandbox="allow-scripts allow-forms"
                className="w-full flex-1 bg-[Canvas]"
              />
            </div>
          )}
        </Dialog.Popup>
      </Dialog.Portal>
    </Dialog.Root>
  );
}
