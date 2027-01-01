import assert from "node:assert/strict";
import { test } from "node:test";
import { planned, where } from "./planned.ts";
import type { Folder, Models } from "./wire.ts";

const folder = (name: string, more: Partial<Folder> = {}): Folder => ({
  name,
  path: `~/${name}`,
  copies: true,
  copy: false,
  busy: false,
  ...more,
});
const FOLDERS = [
  folder("client", { copy: true }),
  folder("site"),
  { ...folder("No folder"), path: null, copies: false },
];
const level = { levels: [], usual: null, own: null, from: "Example" };
const MODELS: Models = {
  models: ["example-1", "example-2"].map((id) => ({ id, name: id, ...level })),
  model: "example-1",
  effort: "low",
};

test("a new run gets what was chosen for it, as far as that is there", () => {
  const usual = planned({}, FOLDERS, MODELS);
  assert.deepEqual([usual.folder?.name, usual.copy, usual.model, usual.effort], ["client", true, "example-1", "low"]);
  const own = planned({ folder: "~/site", copy: true, model: "example-2", effort: "high" }, FOLDERS, MODELS);
  assert.deepEqual([own.folder?.name, own.copy, own.model, own.effort], ["site", true, "example-2", "high"]);
  // Neither is there any more, and no folder has no copies.
  const gone = planned({ folder: "~/gone", model: "gone" }, FOLDERS, MODELS);
  assert.deepEqual([gone.folder?.name, gone.model], ["client", "example-1"]);
  assert.equal(planned({ folder: "", copy: true }, FOLDERS, MODELS).copy, false);
  assert.equal(planned({}, [], null).folder, undefined);
});

test("the user is told where it works", () => {
  const site = folder("site", { busy: true });
  assert.match(where({ folder: site, copy: true }), /separate copy of ~\/site/);
  assert.match(where({ folder: site, copy: false }), /in ~\/site itself\. Another run is at work there/);
  assert.match(where({ folder: FOLDERS[2], copy: false }), /empty folder of its own/);
});
