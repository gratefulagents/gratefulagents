import assert from "node:assert/strict";
import { test } from "node:test";
import { asked, doing, NOTHING, type Talk, taken } from "./talk.ts";
import type { Call, Row, Subagent } from "./wire.ts";

const said = (text: string): Row => ({ is: "said", text, images: [], at: null });
const reply = (html: string, text: string | null = null): Row => ({ is: "reply", html, text, at: null });
const call = (id: string, state: Call["state"] = "done"): Row => ({
  is: "call",
  id,
  kind: "run",
  state,
  verb: "Ran",
  what: "make",
  code: true,
  note: null,
  refused: null,
  opens: true,
  shows: false,
  images: [],
});
const subagent = (id: string, more: Partial<Subagent> = {}): Subagent => ({
  id,
  name: id,
  how: "working",
  told: "",
  code: null,
  since: null,
  took: null,
  steps: 0,
  tokens: 0,
  model: null,
  effort: null,
  when: "now",
  ...more,
});

const keys = ({ rows }: Talk) => rows.map(({ key }) => key);

test("a row keeps its key for as long as it is the same thing", () => {
  const first = taken(NOTHING, { rows: { at: 0, now: [said("Go"), call("1", "now"), call("2", "next")] } }, true);
  const [one, two, three] = keys(first);
  const next = taken(first, { rows: { at: 1, now: [call("1"), call("2", "now"), reply("<p>So</p>")] } }, false);
  assert.deepEqual(keys(next).slice(0, 3), [one, two, three]);
  // What is as it was is the very same, so nothing of it is drawn anew.
  assert.equal(next.rows[0], first.rows[0]);

  // The turn is over: its steps are one row now, and the reply can be copied.
  const work: Row = { is: "work", id: "9", took: 1, did: "ran 2 commands", failed: 0, refused: 0 };
  const over = taken(next, { rows: { at: 1, now: [work, reply("<p>So</p>", "So")] } }, false);
  assert.equal(over.rows.length, 3);
  assert.equal(keys(over)[2], keys(next)[3]);
  assert.ok(!keys(next).includes(keys(over)[1] ?? 0));
});

test("asked for anew, more rows come before those that were there", () => {
  const late = taken(NOTHING, { rows: { at: 40, now: [said("a"), said("a")] } }, true);
  const all = taken(late, { rows: { at: 0, now: [said("b"), said("a"), said("a")] } }, true);
  assert.deepEqual([late.first, all.first], [40, 0]);
  assert.deepEqual(keys(all).slice(1), keys(late));
  // Nor does what is not said any more stay.
  const live = taken(all, { live: { at: 0, now: ["<p>H</p>"] }, waiting: ["x"] }, false);
  assert.equal(doing(live), "Writing");
  const anew = taken(live, { rows: { at: 0, now: [said("b")] } }, true);
  assert.deepEqual([anew.live, anew.waiting, anew.rows.length], [[], [], 1]);
});

test("only the last blocks of a reply come again", () => {
  const one = taken(NOTHING, { live: { at: 0, now: ["a", "b"] } }, true);
  const two = taken(one, { live: { at: 1, now: ["bc", "d"] } }, false);
  assert.deepEqual(two.live, ["a", "bc", "d"]);
  assert.deepEqual(taken(two, { live: { at: 0, now: [] } }, false).live, []);
});

test("subagents come and go one by one", () => {
  const both = taken(NOTHING, { subagents: [subagent("1"), subagent("2")] }, true);
  const now = taken(both, { subagents: [subagent("1", { how: "done" }), subagent("2", { when: "gone" })] }, false);
  assert.deepEqual(
    [...now.subagents.values()].map(({ id, how }) => `${id} ${how}`),
    ["1 done"],
  );
  // Nothing about them is no news of them.
  assert.equal(taken(now, { plan: [] }, false).subagents, now.subagents);
});

test("the last question is the one to answer", () => {
  const ask = (event: number) => ({ is: "asked", event, asks: "Run it?" }) as Row;
  const talk = taken(NOTHING, { rows: { at: 0, now: [ask(1), call("1"), ask(2)] } }, true);
  assert.equal(asked(talk)?.event, 2);
  assert.equal(asked(NOTHING), null);
});
