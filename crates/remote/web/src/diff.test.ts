import assert from "node:assert/strict";
import { test } from "node:test";
import { hunks, linesTold, namedIn, opened, patched, placed, quotedOf, sideOf, trimmed } from "./diff.ts";
import type { Comment } from "./wire.ts";

const DIFF = `diff --git a/src/money.rs b/src/money.rs
--- a/src/money.rs
+++ b/src/money.rs
@@ -3,3 +3,4 @@ impl Money {
     fn round(self) {
-        self.cents
+        let step = self.step();
+        self.cents / step
     }
@@ -20,2 +21,2 @@
-old
+new
 end
\\ No newline at end of file`;

test("each line of a diff has its numbers", () => {
  const [first, second] = hunks(DIFF);
  assert.deepEqual([first?.about, first?.between, second?.between], ["impl Money {", 2, 14]);
  assert.deepEqual(
    first?.lines.map(({ sign, was, is }) => `${sign}${was ?? "."}/${is ?? "."}`),
    [" 3/3", "-4/.", "+./4", "+./5", " 5/6"],
  );
  assert.equal(second?.lines.length, 3);
});

test("all of a patch is there to see before it is allowed", () => {
  const patch = `*** Begin Patch
*** Update File: a.rs
*** Move to: b.rs
@@ fn go
-one
+two
*** Add File: c.md
+# Hi
rm -rf it
*** End Patch`;
  assert.deepEqual(
    patched(patch).map((part) => {
      if (part.is === "file") return `${part.does} ${part.path}`;
      return part.is === "gap" ? `… ${part.about}` : `${part.path}: ${part.lines.map((line) => line.sign).join("")}`;
    }),
    ["Edit a.rs", "Move to b.rs", "… fn go", "b.rs: -+", "New file c.md", "c.md: +", "… rm -rf it"],
  );
  assert.deepEqual(namedIn(patch), ["a.rs", "b.rs", "c.md"]);
});

test("lines are told as the user counts them", () => {
  const [first] = hunks(DIFF);
  const [one, , three] = first?.lines.map(sideOf) ?? [];
  assert.ok(one && three);
  assert.equal(linesTold({ from: one, to: one }), "Line 3");
  assert.equal(linesTold({ from: three, to: one }), "Lines 3–4");
  assert.equal(trimmed("     a\n       b"), "a\n  b");
  assert.equal(trimmed("-    a\n     b"), "-a\n b");
});

test("comments are below the last line they are about", () => {
  const lines = hunks(DIFF).flatMap((part) => part.lines);
  const on = (to: Comment["lines"]["to"], text: string): Comment => ({
    path: "",
    lines: { from: to, to },
    quoted: "",
    text,
  });
  const at = placed([on({ was: 4 }, "gone"), on({ is: 4 }, "new"), on({ is: 99 }, "elsewhere")], lines);
  assert.deepEqual(
    [...at].map(([at, some]) => [at, some.map(({ text }) => text)]),
    [
      [1, ["gone"]],
      [2, ["new"]],
      [-1, ["elsewhere"]],
    ],
  );
  assert.equal(quotedOf(lines.slice(0, 2)), "     fn round(self) {\n-        self.cents");
});

test("long files are closed at first, and stay as the user has them", () => {
  const file = (path: string, added: number) => ({ path, lines: [added, 0] as [number, number] });
  const files = [
    file("a", 200),
    file("long", 301),
    file("b", 300),
    file("c", 300),
    file("d", 300),
    { path: "image", lines: null },
  ];
  const now = opened(files, new Map());
  assert.deepEqual(
    [...now],
    [
      ["a", true],
      ["long", false],
      ["b", true],
      ["c", true],
      ["d", false],
      ["image", true],
    ],
  );
  assert.equal(opened(files, now), now);
  const changed = opened([...files, file("e", 1)], new Map(now).set("a", false));
  assert.deepEqual([changed.get("a"), changed.get("d"), changed.get("e")], [false, false, true]);
});
