import { useState } from "react";
import { Text } from "../code.tsx";
import { Prose } from "../prose.tsx";
import { Button } from "../ui/button.tsx";
import { cn } from "../ui/style.ts";
import type { SlackMessage } from "../wire.ts";

export function SlackPreview({ message, scope }: { message: SlackMessage; scope?: string }) {
  const [raw, showRaw] = useState(false);
  return (
    <section className={cn("rounded-xl px-3.5 py-2.5", scope ? "bg-ground" : "mb-2 ml-6.5 bg-raised")}>
      <header className="mb-1 flex items-center justify-between gap-2 text-small text-quiet">
        <span className="wrap-anywhere">{message.title}</span>
        {scope && (
          <Button look="plain" className="shrink-0 text-ink" onClick={() => showRaw(!raw)}>
            {raw ? "Show preview" : "Show arguments"}
          </Button>
        )}
      </header>
      {scope && raw ? <Text text={scope} className="max-h-none text-ink" /> : <Prose html={message.html} />}
    </section>
  );
}
