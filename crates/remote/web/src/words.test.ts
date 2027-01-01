import assert from "node:assert/strict";
import { test } from "node:test";
import { ago, clock, comes, lasted, many, named, visible } from "./words.ts";

const at = (day: number, hour = 12, minute = 0) => new Date(2030, 4, day, hour, minute).getTime();

test("times are told in as few letters as they need", () => {
  const now = at(20);
  assert.equal(ago(now - 59_000, now), "now");
  assert.equal(ago(now - 27 * 60_000, now), "27m");
  assert.equal(ago(at(20, 9), now), "3h");
  assert.equal(ago(at(17), now), "3d");
  assert.equal(ago(at(1), now), "May 1");
  assert.deepEqual([400, 61_000, 3_725_000].map(lasted), ["0s", "1m 1s", "1h 2m"]);
});

test("a day is named unless it is today", () => {
  const now = at(20, 1);
  const day = (then: number) => clock(then, now).replace(/[\d:]+\s?[AP]?M?$/i, "");
  assert.equal(day(at(20, 0, 30)), "");
  // Only two hours ago, but before midnight.
  assert.equal(day(at(19, 23)), "Yesterday, ");
  assert.equal(day(at(16)), "Thursday, ");
  assert.equal(day(at(2)), "May 2, ");
  assert.match(comes(at(20, 9), now), /^at 9/);
  assert.match(comes(at(21, 9), now), /^tomorrow at 9/);
  assert.match(comes(at(23, 9), now), /^on Thursday at 9/);
  assert.match(comes(at(30, 9), now), /^on May 30 at 9/);
});

test("names and counts read well", () => {
  assert.deepEqual(named("crates/money/src/lib.rs"), ["lib.rs", "crates/money/src"]);
  assert.deepEqual(named("Makefile"), ["Makefile", ""]);
  assert.deepEqual([many(1, "file"), many(1200, "line")], ["1 file", "1,200 lines"]);
  assert.equal(visible("a\u202eb\n\tc"), "a\\u{202e}b\n\tc");
});
