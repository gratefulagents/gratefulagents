// Showing what was written: replies, code in its colours, and what changed.

import { copier, el } from "./dom.js";

/** Longer than this, code keeps one colour, as a phone would stall on it. */
const LONGEST = 60_000;
/** How far in, in letters, what is left of a line goes on at most. */
const DEEP = 16;

const SLASHES = /\/\/[^\n]*|\/\*[\s\S]*?(?:\*\/|$(?![\s\S]))/;
const HASH = /(?<=^|\s)#[^\n]*/;
const DASHES = /--[^\n]*/;
const TAGS = /<!--[\s\S]*?(?:-->|$(?![\s\S]))/;
const QUOTED = /"(?:\\[\s\S]|[^"\\\n])*"?|'(?:\\[\s\S]|[^'\\\n])*'?/;
const TICKS = new RegExp(`${QUOTED.source}|\`(?:\\\\[\\s\\S]|[^\`\\\\])*\`?`);
const TRIPLE = new RegExp(`"""[\\s\\S]*?(?:"""|$(?![\\s\\S]))|'''[\\s\\S]*?(?:'''|$(?![\\s\\S]))|${QUOTED.source}`);
const NUMBER = /\b(?:0[xob][\da-f_]+|\d[\d_]*(?:\.\d[\d_]*)?(?:e[+-]?\d+)?)\w*\b/;
const WORD = /[$@]?[\p{L}_][\p{L}\p{N}_]*/;

const CONSTANTS = new Set("true false null nil none undefined nan True False None".split(" "));

/** Each with what is special to it, what a comment and a string looks like, and
    its keywords. */
const GRAMMARS = {
  rust: {
    // Not the lifetimes, which start as letters in quotes do.
    own: { type: /#!?\[[^\]\n]*\]/, keyword: /'[a-z_]\w*\b(?!')/ },
    comment: SLASHES,
    string: /b?r#*"[\s\S]*?"#*|b?"(?:\\[\s\S]|[^"\\\n])*"?|b?'(?:\\[^\n]{1,8}?|[^'\\\n])'/,
    keywords:
      "as async await break const continue crate dyn else enum extern fn for if impl in let loop match mod move mut pub ref return self Self static struct super trait type unsafe use where while",
  },
  script: {
    comment: SLASHES,
    string: TICKS,
    keywords:
      "as async await break case catch class const continue debugger default delete do else enum export extends finally for from function if implements import in instanceof interface let new of private protected public readonly return static super switch this throw try type typeof var void while with yield",
  },
  c: {
    own: { type: /^[ \t]*#[ \t]*\w+|@\w+/ },
    comment: SLASHES,
    string: TRIPLE,
    keywords:
      "abstract actor alignas any as async auto await bool boolean break byte case catch chan char class companion const constexpr continue data default defer delete do double else enum explicit extends extension extern fallthrough final finally float for foreach fun func function go goto guard if implements import in init inline int interface internal is lateinit let long map mutable namespace new object open operator out override package private protected protocol public range readonly record return sealed select self short signed sizeof static struct super suspend switch template this throw throws trait try type typealias typedef typename union unsigned using val var virtual void volatile when where while yield",
  },
  python: {
    own: { type: /^[ \t]*@[\w.]+/ },
    comment: HASH,
    string: TRIPLE,
    keywords:
      "and as assert async await begin break case class continue def del do elif else elsif end ensure except finally for from global if import in is lambda match module nonlocal not or pass raise require rescue return self super then try unless until when while with yield",
  },
  shell: {
    own: { property: /\$\{?[\w@#?*!-]+\}?|\s--?[a-z][\w-]*/ },
    comment: HASH,
    string: QUOTED,
    keywords: "case do done elif else esac export fi for function if in local return set then until while",
  },
  query: {
    comment: DASHES,
    string: QUOTED,
    keywords:
      "add all alter and as asc begin between by case check column commit constraint create cross default delete desc distinct drop else end exists foreign from full group having in index inner insert into is join key left like limit not null on or order outer primary references returning right rollback select set table then union unique update using values view when where with",
  },
  data: {
    own: {
      type: /^[ \t]*\[\[?[^\]\n]*\]\]?/,
      property: /"(?:\\.|[^"\\\n])*"(?=\s*:)|^[ \t]*(?:- )?[\w.\/-]+(?=\s*[=:](?:\s|$))/,
      // A whole one, not what is part of a name.
      number: /(?<=[\s:=\[,])(?:true|false|null|[-+]?\d[\w.:-]*)(?=[\s,\]}]|$)/,
    },
    comment: HASH,
    string: TRIPLE,
    words: false,
  },
  style: {
    own: { property: /--[\w-]+|[\w-]+(?=\s*:\s)/, number: /#[\da-f]{3,8}\b/ },
    comment: SLASHES,
    string: QUOTED,
    keywords: "",
  },
  markup: {
    own: { called: /<\/?[\w:-]+|\/?>/, property: /[\w:@.-]+(?==["'{])/ },
    comment: TAGS,
    string: /(?<==)(?:"[^"]*"?|'[^']*'?)/,
    words: false,
  },
  prose: {
    own: { called: /^#{1,6} [^\n]*/, string: /`[^`\n]+`/, quiet: /^[ \t]*(?:[-*>]|\d+\.) / },
    comment: TAGS,
    words: false,
  },
};

/** What each grammar is for: the ends of file names, and what fences say. */
const FOR = {
  rust: "rs rust",
  script: "js mjs cjs jsx ts mts cts tsx javascript typescript",
  c: "c h cc cpp cxx hpp hh m mm java kt kts cs go swift scala dart php proto zig c++ objc kotlin csharp golang glsl metal wgsl",
  python: "py pyi rb python ruby gemspec rake ex exs elixir nix",
  shell: "sh bash zsh fish shell console mk make makefile dockerfile justfile env",
  query: "sql psql sqlite lua hs",
  data: "json jsonc json5 yaml yml toml ini cfg conf lock properties editorconfig gitignore",
  style: "css scss sass less",
  markup: "html htm xml svg vue svelte astro plist xhtml",
  prose: "md mdx markdown",
};
const NAMES = new Map(
  Object.entries(FOR).flatMap(([grammar, names]) => names.split(" ").map((name) => [name, grammar])),
);

const made = new Map();

/** The grammar for what is called `name`: a file, or what a fence says. */
function grammar(name = "") {
  const base = name.split("/").pop().toLowerCase();
  const known = NAMES.get(base.split(".").pop());
  if (!known || made.has(known)) return made.get(known);
  const { own = {}, comment, string, keywords = "", words = true } = GRAMMARS[known];
  const parts = { ...own, comment, text: string, count: words && NUMBER, word: words && WORD };
  const find = Object.entries(parts)
    .filter(([, looks]) => looks)
    .map(([kind, looks]) => `(?<${kind}>${looks.source})`);
  const flags = known === "query" || known === "style" ? "gimu" : "gmu";
  const read = {
    find: new RegExp(find.join("|"), flags),
    keywords: new Set(keywords.split(" ")),
    anyCase: known === "query",
  };
  made.set(known, read);
  return read;
}

/** What the word `found` is, by itself and by what is around it. */
function kindOf(found, code, { keywords, anyCase }) {
  const [word] = found;
  const before = code[found.index - 1];
  const after = code.slice(found.index + word.length, found.index + word.length + 2);
  if (before !== "." && keywords.has(anyCase ? word.toLowerCase() : word)) return "keyword";
  if (CONSTANTS.has(word) || /^\p{Lu}[\p{Lu}\p{N}_]+$/u.test(word)) return "number";
  if (/^!?\(/.test(after)) return "called";
  if (before === ".") return "property";
  if (/^\p{Lu}/u.test(word)) return "type";
  return "";
}

/** `code` in its colours, line by line, as what is called `name` is. */
function paint(code, name) {
  const lines = [[]];
  const add = (text, kind) => {
    text.split("\n").forEach((part, at) => {
      if (at) lines.push([]);
      if (part) lines.at(-1).push(kind ? el("span", { className: kind }, part) : part);
    });
  };
  const read = code.length <= LONGEST && grammar(name);
  let at = 0;
  for (const found of read ? code.matchAll(read.find) : []) {
    add(code.slice(at, found.index));
    const [kind] = Object.entries(found.groups).find(([, text]) => text !== undefined);
    const named = { text: "string", count: "number" }[kind] ?? kind;
    add(found[0], kind === "word" ? kindOf(found, code, read) : named);
    at = found.index + found[0].length;
  }
  add(code.slice(at));
  return lines;
}

/** What an agent wrote, made into HTML by `rows.rs`. Its links open beside
    this, and those that lead nowhere on the web are only their words. */
export function prose(html, className = "") {
  const node = el("div", { className, innerHTML: html });
  for (const link of node.querySelectorAll("a")) {
    if (/^(https?|mailto):/i.test(link.getAttribute("href"))) {
      Object.assign(link, { target: "_blank", rel: "noopener noreferrer" });
    } else {
      link.replaceWith(...link.childNodes);
    }
  }
  for (const table of node.querySelectorAll("table")) {
    const wide = el("div", { className: "wide scrolls", tabIndex: 0 });
    table.replaceWith(wide);
    wide.append(table);
  }
  for (const box of node.querySelectorAll("pre")) {
    const code = box.textContent.replace(/\n$/, "");
    const name = box.firstElementChild?.className.replace("language-", "") ?? "";
    const lines = paint(code, name).flatMap((line, at) => (at ? ["\n", ...line] : line));
    const inside = el("pre", { className: "scrolls", tabIndex: 0 }, el("code", {}, lines));
    const head = el("div", { className: "head" }, el("span", {}, name), copier(() => code, "Copy"));
    box.replaceWith(el("figure", { className: "code" }, head, inside));
  }
  return node;
}

/** What the user wrote: as it is, but for code between backticks, as what they
    say about changes has it. */
export function written(text) {
  const parts = text.split(/(?:^|\n+)(`{3,})[^`\n]*\n([\s\S]*?)\n\1(?:\n+|$)/);
  const lines = (some) => some.split(/`([^`\n]+)`/).map((part, at) => (at % 2 ? el("code", {}, part) : part));
  return parts.map((part, at) => {
    // Each is followed by the fence of the next code, and that.
    if (at % 3 === 0) return lines(part);
    return at % 3 === 2 && el("pre", { className: "scrolls" }, part);
  });
}

/** Text in a box of its own, exactly as it is. */
export const text = (what, name) => {
  const lines = name ? paint(what, name).flatMap((line, at) => (at ? ["\n", ...line] : line)) : [what];
  return el("pre", { className: "text", tabIndex: 0 }, lines);
};

/** One line of code. What does not fit goes on a little further in than it
    starts. */
export function codeLine(painted) {
  const made = el("code", {}, painted);
  const [space] = made.textContent.match(/^[ \t]*/);
  made.style.setProperty("--in", `${Math.min(DEEP, space.replaceAll("\t", "    ").length)}ch`);
  return made;
}

const row = (className, sign, line) =>
  el("div", { className: `line ${className}` }, el("span", { className: "sign" }, sign), codeLine(line));

/** An agent's patch, each file under what is done to it. */
export function patched(patch) {
  const node = el("div", { className: "patch", tabIndex: 0 });
  let name = "";
  // The two sides of a part are read as one each, so that a comment over
  // several lines is one.
  let part = [];
  const show = () => {
    const side = (other) => {
      const lines = part.filter(({ sign }) => sign !== other);
      return new Map(paint(lines.map(({ line }) => line).join("\n"), name).map((line, at) => [lines[at], line]));
    };
    const [is, was] = [side("-"), side("+")];
    const kind = { "+": "added", "-": "removed", " ": "" };
    node.append(...part.map((one) => row(kind[one.sign], one.sign, (is.get(one) ?? was.get(one)))));
    part = [];
  };
  for (const line of patch.split("\n")) {
    if (/^[-+ ]/.test(line)) {
      part.push({ sign: line[0], line: line.slice(1) });
      continue;
    }
    show();
    const [, does, path] = line.match(/^\*\*\* (?:(\w+) File: |Move to: )(.*)$/) ?? [];
    if (path !== undefined) {
      name = path;
      const words = { Add: "New file", Update: "Edit", Delete: "Delete" }[does] ?? "Move to";
      node.append(el("div", { className: "file" }, el("span", {}, words), " ", el("b", {}, path)));
    } else if (line.startsWith("@@")) {
      node.append(el("div", { className: "gap" }, line.replace(/^@@ ?/, "")));
    } else if (line && !/^\*\*\* (Begin|End) Patch$/.test(line)) {
      node.append(row("", "", [line]));
    }
  }
  show();
  return node;
}

/** The parts of `diff`, which is of one file and as Git writes it: each line
    with its number before and now, and how many come between two of them. */
export function parts(diff, name) {
  const all = [];
  let last;
  let [was, is] = [1, 1];
  for (const line of diff.split("\n")) {
    const [, from, to, about] = line.match(/^@@ -(\d+)(?:,\d+)? \+(\d+)(?:,\d+)? @@ ?(.*)$/) ?? [];
    if (from !== undefined) {
      const between = Math.max(0, +to - is);
      all.push((last = { about, between, lines: [] }));
      [was, is] = [+from, +to];
    } else if (!last) {
      continue;
    } else if (line[0] === "+") {
      last.lines.push({ sign: "+", is: is++, text: line.slice(1) });
    } else if (line[0] === "-") {
      last.lines.push({ sign: "-", was: was++, text: line.slice(1) });
    } else if (line[0] === " ") {
      last.lines.push({ sign: " ", was: was++, is: is++, text: line.slice(1) });
    }
  }
  for (const { lines } of all) {
    for (const other of ["+", "-"]) {
      const side = lines.filter(({ sign }) => sign !== other);
      const painted = paint(side.map(({ text }) => text).join("\n"), name);
      side.forEach((line, at) => (line.painted = painted[at]));
    }
  }
  return all;
}
