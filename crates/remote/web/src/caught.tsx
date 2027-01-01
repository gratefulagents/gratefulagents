import { Component, type ReactNode } from "react";
import { Face } from "./crew.tsx";
import { leave, place } from "./route.ts";
import { Button } from "./ui/button.tsx";

/** Keeps a mistake in what is inside from taking the rest of the page with it. */
export class Caught extends Component<{ children: ReactNode }, { broke: boolean }> {
  state = { broke: false };

  static getDerivedStateFromError() {
    return { broke: true };
  }

  render() {
    if (!this.state.broke) return this.props.children;
    return (
      <div
        role="alert"
        className="grid h-full place-content-center justify-items-center gap-3 px-8 py-12 text-center text-balance text-quiet"
      >
        <Face mood="out" className="size-14" />
        <p>This can’t be shown because of a mistake in the app. Reload it, or look at this on your Mac.</p>
        <div className="flex gap-2.5 pt-1">
          {place.get().run && (
            <Button look="soft" onClick={() => leave("#/")}>
              All runs
            </Button>
          )}
          <Button onClick={() => location.reload()}>Reload</Button>
        </div>
      </div>
    );
  }
}
