// What people and agents wrote.

import { createElement, memo, type ReactNode, useMemo } from "react";
import { Code } from "./code.tsx";
import { cn } from "./ui/style.ts";

/** What a reply is made of. Of anything else only its words are shown. */
const KNOWN = new Set(
  "p h1 h2 h3 h4 h5 h6 ul ol li blockquote hr br strong em del code table thead tbody tr th td".split(" "),
);

/** What only holds others, where the space between them is no text. */
const HOLDS = new Set("table thead tbody tr ul ol".split(" "));

function inside(node: Element) {
  const all = [...node.childNodes];
  return (HOLDS.has(node.localName) ? all.filter((one) => one instanceof Element) : all).map(drawn);
}

function drawn(node: Node, key: number): ReactNode {
  if (!(node instanceof Element)) return node.nodeType === Node.TEXT_NODE ? node.textContent : null;
  const name = node.localName;
  switch (name) {
    case "a": {
      const href = node.getAttribute("href") ?? "";
      // One that leads nowhere on the web is only its words.
      if (!/^(https?|mailto):/i.test(href)) return inside(node);
      return (
        <a key={key} href={href} target="_blank" rel="noopener noreferrer">
          {inside(node)}
        </a>
      );
    }
    case "pre": {
      const language = node.firstElementChild?.className.replace("language-", "") ?? "";
      return <Code key={key} code={(node.textContent ?? "").replace(/\n$/, "")} name={language} />;
    }
    case "table":
      return (
        <div key={key} className="wide" tabIndex={0}>
          <table>{inside(node)}</table>
        </div>
      );
    case "input":
      return <input key={key} type="checkbox" checked={node.hasAttribute("checked")} disabled readOnly />;
    case "ol":
      return (
        <ol key={key} start={Number(node.getAttribute("start") ?? 1)}>
          {inside(node)}
        </ol>
      );
    case "hr":
    case "br":
      return createElement(name, { key });
  }
  return KNOWN.has(name) ? createElement(name, { key }, inside(node)) : inside(node);
}

const parser = new DOMParser();

/** What an agent wrote, made into HTML by `rows.rs`. */
export const Prose = memo(function Prose({ html, className }: { html: string; className?: string }) {
  const nodes = useMemo(() => inside(parser.parseFromString(html, "text/html").body), [html]);
  return <div className={cn("prose", className)}>{nodes}</div>;
});

/** What the user or an agent wrote to another: as it is, but for code between
    backticks, as what is said about changes has it. */
export function Written({ text }: { text: string }) {
  const parts = text.split(/(?:^|\n+)(`{3,})[^`\n]*\n([\s\S]*?)\n\1(?:\n+|$)/);
  return parts.map((part, at) => {
    // Each is followed by the fence of the next code, and that.
    if (at % 3 === 1) return null;
    if (at % 3 === 2) {
      return (
        <pre key={at} className="my-1.5 overflow-x-auto rounded-xl bg-ground/55 px-3 py-2 font-mono text-[0.8rem]">
          {part}
        </pre>
      );
    }
    return part.split(/`([^`\n]+)`/).map((words, odd) =>
      odd % 2 ? (
        <code key={`${at} ${odd}`} className="font-mono text-[0.88em]">
          {words}
        </code>
      ) : (
        words
      ),
    );
  });
}
