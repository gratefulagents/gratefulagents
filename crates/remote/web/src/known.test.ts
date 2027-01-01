import assert from "node:assert/strict";
import { test } from "node:test";
import { thinking } from "./known.ts";
import type { Model } from "./wire.ts";

const level = (id: string) => ({ id, name: id.toUpperCase() });
const ALL: Model[] = [
  {
    id: "example-1",
    name: "Example 1",
    from: "Example",
    levels: ["low", "high"].map(level),
    usual: "low",
    own: "high",
  },
  { id: "example-2", name: "Example 2", from: "Example", levels: ["low"].map(level), usual: null, own: "low" },
  { id: "plain", name: "Plain", from: "Example", levels: [], usual: null, own: null },
];

const told = (model: string, effort: string | null) => {
  const { model: is, level, levels } = thinking({ model, effort }, ALL);
  return [is.name, level.name, levels.length];
};

test("a model thinks at a level it has", () => {
  assert.deepEqual(told("example-1", "low"), ["Example 1", "LOW", 2]);
  // None was chosen, and then one it does not have.
  assert.deepEqual(told("example-1", null), ["Example 1", "LOW", 2]);
  assert.deepEqual(told("example-1", "most"), ["Example 1", "HIGH", 2]);
  // It is not known which one it uses by itself.
  assert.deepEqual(told("example-2", null), ["Example 2", "Default", 2]);
  assert.deepEqual(told("plain", "low"), ["Plain", "Default", 0]);
});

test("a model that is on no list is still one to choose", () => {
  const { models, model } = thinking({ model: "gone" }, ALL);
  assert.deepEqual([models.length, model.name], [4, "gone"]);
});
