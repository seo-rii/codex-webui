import assert from "node:assert/strict";
import test from "node:test";

import { mergePageByKey, rememberPageProfiles, resolveSessionListPatch } from "../src/lib/session-pages.ts";

test("combines pages in order, visiting each row once and preserving the original objects", () => {
  const first = Array.from({ length: 2_000 }, (_, i) => ({ id: String(i), profileId: "a" }));
  const other = { id: "0", profileId: "b" };
  const extra = [other, { ...first[0] }, { ...other }];
  let visits = 0;
  const combined = mergePageByKey(first, extra, (entry) => {
    visits++;
    return `${entry.profileId}:${entry.id}`;
  });
  assert.equal(visits, first.length + extra.length);
  assert.equal(combined.length, first.length + 1);
  assert.equal(combined.at(-1), other);
  for (const [i, original] of first.entries()) assert.equal(combined[i], original);
});

test("a page of profile hints only copies the profile map when a mapping changes", () => {
  const known = Object.freeze({ older: "a", saved: "b" });
  assert.equal(rememberPageProfiles(known, [{ id: "saved", profileId: "b" }, { id: "unknown" }]), known);
  const result = rememberPageProfiles(known, [
    { id: "new", profileId: "c" }, { id: "saved", profileId: "d" }, { id: "new", profileId: "a" }
  ]);
  assert.deepEqual(result, { older: "a", saved: "d", new: "a" });
});

test("patches preserve server order and fall back on ambiguous IDs, missing or hidden rows", () => {
  const existing = { id: "keep", profileId: "a" };
  const added = { id: "new", profileId: "a" };
  const updated = { id: "keep", profileId: "a", name: "Updated" };
  const hidden = { id: "hidden", isSubagent: true };
  const other = { id: "keep", profileId: "b" };
  const resolve = (sessions, upserts, sessionIds) =>
    resolveSessionListPatch(sessions, { upserts, sessionIds }, (row) => row.isSubagent);
  assert.deepEqual(resolve([existing], [updated, added], ["new", "keep"]), [added, updated]);
  assert.equal(resolve([existing], [], ["keep"])[0], existing);
  assert.equal(resolve([existing, other], [], ["keep"]), null);
  assert.equal(resolve([], [updated, other], ["keep"]), null);
  assert.equal(resolve([existing], [], ["keep", "keep"]), null);
  assert.equal(resolve([], [], ["missing"]), null);
  assert.equal(resolve([hidden], [], ["hidden"]), null);
  assert.equal(resolve([], [hidden], ["hidden"]), null);
});
