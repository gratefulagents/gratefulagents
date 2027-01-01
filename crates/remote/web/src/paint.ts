// Code in its colours. This is large and comes only once there is some.

import type { ElementContent } from "hast";
import dockerfile from "highlight.js/lib/languages/dockerfile";
import { common, createLowlight } from "lowlight";
import type { Token } from "./code.tsx";

const lights = createLowlight({ ...common, dockerfile });

/** What files are in that are not called so. */
const ENDS: Record<string, string> = {
  conf: "ini",
  env: "bash",
  fish: "bash",
  justfile: "makefile",
  lock: "ini",
  mdx: "markdown",
  properties: "ini",
  svelte: "xml",
  vue: "xml",
};

/** The language of what is called `name`: a file, or what a fence says. */
function language(name: string) {
  const file = name.split("/").pop()?.toLowerCase() ?? "";
  const end = file.split(".").pop() ?? "";
  const is = ENDS[end] ?? end;
  return lights.registered(is) ? is : null;
}

/** `code` line by line, as what is called `name` is, or null if nobody knows
    how that is. */
export function paint(code: string, name: string): Token[][] | null {
  const is = language(name);
  if (!is) return null;
  const lines: Token[][] = [[]];
  const add = (nodes: ElementContent[], kind: string) => {
    for (const node of nodes) {
      if (node.type === "element") add(node.children, [node.properties.className].flat().join(" "));
      if (node.type !== "text") continue;
      node.value.split("\n").forEach((text, at) => {
        if (at) lines.push([]);
        if (text) lines.at(-1)?.push({ kind, text });
      });
    }
  };
  add(lights.highlight(is, code).children as ElementContent[], "");
  return lines;
}
