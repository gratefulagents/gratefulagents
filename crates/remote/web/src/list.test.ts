import assert from "node:assert/strict";
import { test } from "node:test";
import { fits, parted, runsOf, sorted, summed } from "./list.ts";
import type { Project, Run } from "./wire.ts";

const NOW = new Date(2030, 4, 20, 12).getTime();
const HOUR = 60 * 60_000;

const run = (id: string, more: Partial<Run> = {}): Run => ({
  id,
  title: `Run ${id}`,
  project: "calculator",
  folder: "~/calculator",
  status: "done",
  asks: false,
  unread: false,
  says: null,
  model: "example-1",
  effort: null,
  updated_at: NOW - HOUR,
  words: null,
  ...more,
});

const told = (parts: ReturnType<typeof parted>) => parts.map(([name, some]) => `${name}: ${some.map(({ id }) => id)}`);

test("those that need the user come first, and then by when they changed", () => {
  const runs = [
    run("old", { updated_at: NOW - 40 * 24 * HOUR }),
    run("a"),
    run("b"),
    run("night", { updated_at: NOW - 13 * HOUR }),
    run("works", { status: "running" }),
    // It asks while its subagents go on.
    run("asks", { status: "running", asks: true }),
    run("new", { unread: true }),
  ];
  assert.deepEqual(told(parted(runs, NOW)), [
    "Needs you: asks",
    "Working: works",
    "Unread: new",
    "Today: b,a",
    "Yesterday: night",
    "Older: old",
  ]);
  assert.equal(summed(runs), "1 needs you, 1 working, 1 unread");
  assert.equal(summed([run("a")]), "Nothing needs you");
});

test("the run that steers a project is above the others", () => {
  const project = { coordinator: "lead" } as Project;
  const runs = [run("a", { status: "running" }), run("lead")];
  assert.deepEqual(told(parted(runs, NOW, project)), ["Project conversation: lead", "Working: a"]);
  const asks = [run("lead", { asks: true, status: "asking" })];
  assert.deepEqual(told(parted(asks, NOW, project)), ["Needs you: lead"]);
});

test("projects are listed by when they were used last, those without runs at the end", () => {
  const all = new Map(
    [run("a"), run("lead", { updated_at: NOW }), run("b", { updated_at: NOW - 2 * HOUR })].map((one) => [one.id, one]),
  );
  const project = (id: string, runs: string[], coordinator: string | null = null) =>
    ({ id, runs, coordinator }) as Project;
  const steered = project("steered", ["b", "deleted"], "lead");
  assert.deepEqual(
    runsOf(steered, all).map(({ id }) => id),
    ["lead", "b"],
  );
  const some = [project("none", []), project("one", ["a"]), project("gone", ["deleted"]), steered];
  assert.deepEqual(
    sorted(some, all).map(({ id }) => id),
    ["steered", "one", "none", "gone"],
  );
});

test("a run is found by all it says", () => {
  const one = run("a", { title: "Fix the login form", says: "Done." });
  assert.ok(fits(one, "LOGIN calc"));
  assert.ok(fits(one, ""));
  assert.ok(!fits(one, "login website"));
  assert.ok(fits(run("b", { asks: true }), "needs"));
});
