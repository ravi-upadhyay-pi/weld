import assert from "node:assert/strict";
import debug from "debug";
import { formatDuration } from "./format.mjs";

assert.equal(formatDuration(120_000), "2m");
assert.equal(formatDuration(5_000), "5s");
debug.enable("weld:test");
assert.equal(debug.enabled("weld:test"), true);
assert.equal(debug.enabled("other"), false);
console.log("ok");
