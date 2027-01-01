import assert from "node:assert/strict";
import { test } from "node:test";
import { planned, type Wish, where } from "./planned.ts";
import type { Folder, Models, Project } from "./wire.ts";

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

test("what is begun in a project stays in it", () => {
  const projects = [
    { id: "web", name: "Web", folders: ["~/docs", "~/site"] },
    { id: "trip", name: "Trip", folders: [] as string[] },
  ] as Project[];
  // The last run had no folder.
  const folders = [...FOLDERS].reverse();
  const begun = (wish: Wish) => {
    const { folder, project } = planned(wish, folders, MODELS, projects);
    return [folder?.name, project?.name];
  };
  // Its folder says that by itself.
  assert.deepEqual(begun({ project: "web" }), ["site", undefined]);
  assert.deepEqual(begun({ project: "web", folder: "" }), ["No folder", "Web"]);
  assert.deepEqual(begun({ project: "trip" }), ["No folder", "Trip"]);
  assert.deepEqual(begun({ project: "trip", folder: "~/client" }), ["client", undefined]);
});

test("without its project a run starts nowhere until the user chooses", () => {
  const begun = (wish: Wish, projects: Project[] | null) => {
    const { folder, gone } = planned({ project: "trip", ...wish }, FOLDERS, MODELS, projects);
    return [folder?.name, gone];
  };
  // It may still be there, as nobody told of any yet.
  assert.deepEqual(begun({}, null), [undefined, false]);
  assert.deepEqual(begun({ folder: "" }, null), [undefined, false]);
  assert.deepEqual(begun({}, []), [undefined, true]);
  assert.deepEqual(begun({ folder: "" }, []), [undefined, true]);
  assert.deepEqual(begun({ folder: "~/site" }, []), ["site", false]);
  assert.deepEqual(begun({ project: undefined, folder: "" }, []), ["No folder", false]);
});

test("the user is told where it works", () => {
  const site = folder("site", { busy: true });
  const told = (folder?: Folder, copy = false, project?: Project) => where({ folder, copy, project, gone: false });
  assert.match(told(site, true), /separate copy of ~\/site/);
  assert.match(told(site), /in ~\/site itself\. Another run is at work there/);
  assert.match(told(FOLDERS[2]), /^It works in an empty folder of its own/);
  assert.match(told(FOLDERS[2], false, { name: "Trip" } as Project), /^It is part of Trip\. It works in an empty/);
  assert.equal(told(), "");
  assert.match(where({ ...planned({ project: "trip" }, FOLDERS, MODELS) }), /^Its project was deleted or archived/);
});
