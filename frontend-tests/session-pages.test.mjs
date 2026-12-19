import assert from "node:assert/strict";
import test from "node:test";

import {
  getDisplayThreadTitle,
  inferDisplayThreadTitle,
  isHiddenSessionSummary,
  isPlaceholderThreadTitle,
  isSubagentSessionSummary,
  mergePageByKey,
  rememberPageProfiles,
  resolveSessionListPatch
} from "../src/lib/session-pages.ts";

test("subagents stay hidden with either normalized metadata or native thread lineage", () => {
  for (const metadata of [
    { isSubagent: true },
    { agentNickname: "Ada" },
    { agentRole: "worker" },
    { parentThreadId: "parent" },
    { parent_thread_id: "parent" },
    { source: { subagent: "compact" } },
    { source: { subAgent: { thread_spawn: { parent_thread_id: "parent" } } } },
    { source: { subAgent: "review" } },
    { source: "subAgentThreadSpawn" }
  ]) {
    const session = { isSubagent: false, name: "New session", preview: "", ...metadata };
    assert.equal(isSubagentSessionSummary(session), true);
    assert.equal(isHiddenSessionSummary(session), true);
  }
  for (const metadata of [
    { attachedToThreadId: "owner" }, { ephemeral: true }, { source: { internal: "guardian" } },
    { attached_to_thread_id: "owner" }, { source: "internal_guardian" }
  ]) {
    assert.equal(isSubagentSessionSummary(metadata), false);
    assert.equal(isHiddenSessionSummary(metadata), true);
  }
});

test("ordinary sessions remain visible regardless of title, fork origin or collaboration recipient", () => {
  for (const session of [
    { name: null, preview: "" },
    { name: "New session", source: "appServer", status: "running" },
    { name: "Review", source: { custom: "subAgent" }, agentRole: " ", agentNickname: "" },
    { id: "fork", sessionId: "parent", forkedFromId: "parent", parentThreadId: null },
    { receiverThreadIds: ["parent"], attachedToThreadId: " ", ephemeral: false }
  ]) {
    assert.equal(isHiddenSessionSummary(session), false);
  }
});

test("preview titles are a display fallback and leave user-entered names alone", () => {
  const localeTitle = "새 스레드";
  const title = (name, preview) => getDisplayThreadTitle(name, preview, localeTitle);
  assert.equal(title(" Custom title ", () => assert.fail("preview should be lazy")), "Custom title");
  assert.equal(title("New session plan", "Other"), "New session plan");
  assert.equal(isPlaceholderThreadTitle("New session", localeTitle), false);
  assert.equal(title("New session", "  "), "New session");
  assert.equal(title(" NEW SESSION ", () => "/plan $design Update search. More details"), "Update search");
  assert.equal(title("New thread", "검색 기능 개선해줘"), "검색 기능 개선");
  assert.equal(title(localeTitle, "# Header - notes"), "Header");
  assert.equal(title(null, ""), null);
  assert.equal(inferDisplayThreadTitle("x".repeat(61)), "x".repeat(60) + "...");
});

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
  assert.equal(resolve([existing], [{ ...existing, isSubagent: true }], ["keep"]), null);
  assert.deepEqual(resolve([existing], [{ ...existing, isSubagent: true }], []), []);
});
