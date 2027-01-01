import { useState } from "react";
import { Text } from "../code.tsx";
import { linesTold, trimmed } from "../diff.ts";
import { Area, Field } from "../ui/choice.tsx";
import { FormSheet } from "../ui/sheet.tsx";
import { Quiet } from "../ui/text.tsx";
import type { Comment } from "../wire.ts";
import { named } from "../words.ts";

/** Lets the user write what they say about some lines, or change what they said
    `before`. */
export function CommentSheet({
  about: { path, lines, quoted },
  before = "",
  keep,
}: {
  about: Omit<Comment, "text">;
  before?: string;
  keep: (text: string) => void;
}) {
  const [text, write] = useState(before);
  const words = text.trim();
  return (
    <FormSheet title="Comment" label={before ? "Save" : "Add comment"} ready={!!words} act={() => keep(words)}>
      <Quiet>
        {linesTold(lines)} of {named(path)[0]}
      </Quiet>
      <Text text={trimmed(quoted)} name={path} className="max-h-36 bg-ground" />
      <Field>
        <Area
          autoFocus
          aria-label="Your comment"
          placeholder="Say what should be different here"
          className="min-h-18 py-1.5"
          value={text}
          onChange={({ target }) => write(target.value)}
          onFocus={({ target }) => target.setSelectionRange(target.value.length, target.value.length)}
        />
      </Field>
    </FormSheet>
  );
}
