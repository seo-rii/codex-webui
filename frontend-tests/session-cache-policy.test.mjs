import assert from "node:assert/strict";
import test from "node:test";

import {
  SESSION_CACHE_INTERACTIVE_DELAY_MS,
  SessionCacheTimer,
  SESSION_CACHE_STREAM_IDLE_DELAY_MS,
  sessionCacheModeForStreamEvent,
  sessionCachePersistDelay
} from "../src/lib/session-cache-policy.ts";

test("defers browser snapshots until streamed deltas become idle", () => {
  assert.equal(sessionCacheModeForStreamEvent({ kind: "notification", method: "item/agentMessage/delta" }), "stream");
  assert.equal(sessionCachePersistDelay("stream"), SESSION_CACHE_STREAM_IDLE_DELAY_MS);
  assert.ok(SESSION_CACHE_STREAM_IDLE_DELAY_MS > SESSION_CACHE_INTERACTIVE_DELAY_MS);
});

test("flushes terminal and queue state without the stream idle delay", () => {
  for (const method of ["turn/completed", "thread/status/changed", "codex-webui/queueUpdated", "error"]) {
    assert.equal(sessionCacheModeForStreamEvent({ kind: "notification", method }), "terminal");
  }
  assert.equal(sessionCachePersistDelay("terminal"), SESSION_CACHE_INTERACTIVE_DELAY_MS);
});

test("keeps interactive local mutations responsive", () => {
  assert.equal(sessionCachePersistDelay("interactive"), SESSION_CACHE_INTERACTIVE_DELAY_MS);
});

test("a streaming burst extends one timer and never delays a terminal snapshot", (t) => {
  t.mock.timers.enable({ apis: ["setTimeout", "Date"], now: 1 });
  const scheduled = t.mock.method(globalThis, "setTimeout");
  const timer = new SessionCacheTimer();
  const writes = [];
  for (let i = 0; i < 100; i++) {
    timer.schedule("stream", () => writes.push("stream"));
    t.mock.timers.tick(10);
  }
  assert.equal(scheduled.mock.callCount(), 1);
  t.mock.timers.tick(SESSION_CACHE_STREAM_IDLE_DELAY_MS - 11);
  assert.deepEqual(writes, []);
  t.mock.timers.tick(1);
  assert.deepEqual(writes, ["stream"]);
  timer.schedule("stream", () => writes.push("obsolete"));
  timer.schedule("terminal", () => writes.push("terminal"));
  timer.schedule("stream", () => writes.push("postpone"));
  t.mock.timers.tick(SESSION_CACHE_INTERACTIVE_DELAY_MS);
  assert.deepEqual(writes, ["stream", "terminal"]);
  timer.schedule("interactive", () => writes.push("canceled"));
  timer.cancel();
  t.mock.timers.tick(SESSION_CACHE_STREAM_IDLE_DELAY_MS);
  assert.deepEqual(writes, ["stream", "terminal"]);
});
