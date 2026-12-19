import assert from "node:assert/strict";
import test from "node:test";

import { isEmptyIdleHistory, isUnchangedCompletionProbe } from "../src/lib/session-completion.ts";

test("only fully hydrated empty idle sessions can skip the tail read", () => {
  const empty = {
    thread: { status: "idle", turns: [] }, activeTurnId: null, pendingRequests: [],
    hydration: { state: "complete", totalTurns: 0 }
  };
  assert.equal(isEmptyIdleHistory(empty), true);
  for (const change of [
    { thread: { status: "running", turns: [] } }, { activeTurnId: "waiting" },
    { thread: { status: "idle", turns: [{ id: "one" }] } }, { pendingRequests: [{}] },
    { hydration: { state: "loading", totalTurns: 0 } }, { hydration: { state: "complete", totalTurns: null } }
  ]) assert.equal(isEmptyIdleHistory({ ...empty, ...change }), false);
});

test("an idle metadata probe can stop only at the exact previously verified answer", () => {
  const stable = {
    turnId: "one", completionVersion: "v1", sourceStable: true, settled: true,
    expectedTurnReady: false, threadStatus: "completed"
  };
  const check = changes => isUnchangedCompletionProbe({ ...stable, ...changes }, null, "one", "v1");
  assert.equal(check({}), true);
  for (const change of [
    { turnId: null }, { turnId: "new" }, { sourceStable: false }, { settled: false },
    { expectedTurnReady: true }, { threadStatus: "running" }, { completionVersion: "v2" }
  ]) assert.equal(check(change), false);
  assert.equal(isUnchangedCompletionProbe(stable, "new", "one", "v1"), false);
  assert.equal(isUnchangedCompletionProbe(stable, null, "one", null), false);
  assert.equal(isUnchangedCompletionProbe(stable, null, null, "v1"), false);
});
