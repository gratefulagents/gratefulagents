import { useState } from "react";
import { type Chosen, thinking } from "../known.ts";
import { Choice, Group, Slide } from "../ui/choice.tsx";
import { Sheet } from "../ui/sheet.tsx";
import { Quiet } from "../ui/text.tsx";

/** Lets the user choose what something thinks with. `when` says from when on, if
    not at once. */
export function ModelSheet({
  chosen,
  choose,
  when,
}: {
  chosen: Chosen;
  choose: (what: Chosen) => void;
  when?: string;
}) {
  const [now, know] = useState(chosen);
  const change = (what: Chosen) => {
    know({ ...now, ...what });
    choose(what);
  };
  const { models, model, level, levels } = thinking(now);
  const slide = levels.length > 1 && (
    <Slide
      label="Thinking"
      names={levels.map(({ name }) => name)}
      at={levels.indexOf(level)}
      act={(at) => change({ effort: levels[at]?.id })}
    />
  );
  return (
    <Sheet title="Model" foot={slide}>
      {when && <Quiet>{when}</Quiet>}
      {[...new Set(models.map(({ from }) => from))].map((from) => (
        <Group key={from} title={from}>
          {models
            .filter((one) => one.from === from)
            .map(({ id, name }) => (
              <Choice key={id} name={name} chosen={id === model.id} onClick={() => change({ model: id })} />
            ))}
        </Group>
      ))}
    </Sheet>
  );
}
