import assert from "node:assert/strict";
import test from "node:test";

import {
  captureSessionListScroll,
  findSelectedSessionSummary,
  getDisplayThreadTitle,
  inferDisplayThreadTitle,
  isHiddenSessionSummary,
  isPlaceholderThreadTitle,
  isSubagentSessionSummary,
  mergePageByKey,
  rememberPageProfiles,
  resolveSessionListPatch
} from "../src/lib/session-pages.ts";

test("session selection respects profiles and uses a legacy unprofiled row only as a fallback", () => {
  const first = { id: "same", profileId: "a", tags: ["one"] };
  const second = { id: "same", profileId: "b", tags: ["two"] };
  const legacy = { id: "same" };
  assert.equal(findSelectedSessionSummary([first, legacy, second], "same", "b"), second);
  assert.equal(findSelectedSessionSummary([first, second], "same", "other"), null);
  assert.equal(findSelectedSessionSummary([first, legacy], "same", "b"), legacy);
  assert.equal(findSelectedSessionSummary([first, second], "same", null), first);
  assert.equal(findSelectedSessionSummary([first], null, null), null);
});

test("deep sidebar scrolling preserves the exact row with logarithmic geometry reads", () => {
  let reads = 0;
  const list = { scrollTop: 0, getBoundingClientRect: () => ({ top: 42 }) };
  let top = 0;
  list.children = Array.from({ length: 4096 }, (_, i) => {
    const row = {
      parentElement: list,
      dataset: { sessionId: String(i % 2048) },
      hasAttribute: (key) => key === "data-session-id",
      top,
      getBoundingClientRect() {
        reads++;
        return { top: 42 + this.top - list.scrollTop };
      }
    };
    top += 64 + i % 3 * 20;
    return row;
  });
  assert.equal(captureSessionListScroll(list), null);
  assert.equal(reads, 0);

  const target = list.children[4011];
  const before = target.top - 10;
  list.scrollTop = before;
  const restore = captureSessionListScroll(list);
  for (let i = 4011; i < list.children.length; i++) list.children[i].top += 85;
  restore();
  assert.equal(list.scrollTop, before + 85);
  assert.ok(reads <= 14, `expected at most 14 row reads, got ${reads}`);

  const removed = captureSessionListScroll(list);
  target.parentElement = null;
  target.top = 0;
  removed();
  assert.equal(list.scrollTop, before + 85);
});

test("pagination controls and empty lists cannot become the sidebar scroll anchor", () => {
  const list = { scrollTop: 150, children: [], getBoundingClientRect: () => ({ top: 20 }) };
  assert.equal(captureSessionListScroll(list), null);
  list.children.push(
    { getBoundingClientRect: () => ({ top: 15 }), hasAttribute: () => true },
    { getBoundingClientRect: () => ({ top: 60 }), hasAttribute: () => false }
  );
  assert.equal(captureSessionListScroll(list), null);
});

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
