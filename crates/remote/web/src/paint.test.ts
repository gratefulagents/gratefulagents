import assert from "node:assert/strict";
import { test } from "node:test";
import { paint } from "./paint.ts";

test("code is painted line by line", () => {
  const lines = paint('fn go() {\n  /* one\n  two */ "a"\n}', "src/main.rs");
  assert.deepEqual(
    lines?.map((line) => line.map(({ text }) => text).join("")),
    ["fn go() {", "  /* one", '  two */ "a"', "}"],
  );
  assert.equal(lines?.[0]?.[0]?.kind, "hljs-keyword");
  // A comment goes on on the next line.
  assert.deepEqual(
    lines?.[2]?.map(({ kind }) => kind),
    ["hljs-comment", "", "hljs-string"],
  );
});

test("a file is known by its name", () => {
  for (const name of ["Dockerfile", "a/Makefile", "Cargo.lock", "app.tsx", "page.vue", "sh", "toml"]) {
    assert.ok(paint("a", name), name);
  }
  assert.equal(paint("a", "notes.unknown"), null);
  assert.equal(paint("a", ""), null);
});
