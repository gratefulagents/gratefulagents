import { GitPullRequest } from "lucide-react";
import { Group, LinkChoice } from "../ui/choice.tsx";
import { Sheet } from "../ui/sheet.tsx";
import { useTalk } from "./scene.tsx";

/** The pull requests that were opened in a run. */
export function PullsSheet() {
  const pulls = useTalk((talk) => talk.pulls);
  return (
    <Sheet title="Pull requests">
      <Group>
        {pulls.map(({ title, repo, number, url }) => {
          const name = `${repo} #${number}`;
          return (
            <LinkChoice key={url} sign={<GitPullRequest />} name={title || name} about={title && name} href={url} />
          );
        })}
      </Group>
    </Sheet>
  );
}
