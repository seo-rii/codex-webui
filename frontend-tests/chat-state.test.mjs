import assert from "node:assert/strict";
import test from "node:test";

import {
  applyStreamEvent,
  createConversationState,
  getCommandOutput,
  getTurnHistoryItems,
  mergeConversationState,
  mergeConversationTurnState,
  sessionStateKey
} from "../src/lib/chat-state.ts";

test("session state keys isolate duplicate ids across profiles", () => {
  assert.notEqual(sessionStateKey("duplicate", "profile-a"), sessionStateKey("duplicate", "profile-b"));
  assert.equal(sessionStateKey("duplicate", null), sessionStateKey("duplicate", "default"));
});

test("generated thread titles accept Codex snake-case notifications", () => {
  const current = createConversationState(detailWithItems([], "completed"));
  const updated = applyStreamEvent(current, {
    kind: "notification",
    method: "thread/name/updated",
    params: {
      thread_id: "session-1",
      thread_name: "Generated conversation title"
    }
  });

  assert.equal(updated.thread.name, "Generated conversation title");
});

function detailWithItems(items, status = "running") {
  return {
    thread: {
      id: "session-1",
      preview: "",
      name: null,
      cwd: "/tmp",
      status,
      createdAt: 1,
      updatedAt: 1,
      isSubagent: false,
      agentNickname: null,
      agentRole: null,
      turns: [
        {
          id: "turn-1",
          items,
          status: status === "running" ? "inProgress" : "completed",
          error: null,
          startedAt: 1,
          completedAt: status === "running" ? null : 2,
          durationMs: status === "running" ? null : 1
        }
      ]
    },
    preferences: {},
    selectedSkills: [],
    goal: null,
    attachments: [],
    queue: {
      sessionId: "session-1",
      items: [],
      resumeRequired: false,
      updatedAt: null
    },
    pendingRequests: [],
    activeTurnId: status === "running" ? "turn-1" : null,
    tokenUsage: null,
    hydration: {
      state: "complete",
      loadedTurns: 1,
      totalTurns: 1,
      remainingTurns: 0,
      message: null,
      recovery: {
        available: false,
        issue: null,
        totalLines: null,
        recoverableLines: null,
        skippedLines: null
      }
    },
    cacheVersion: "v1",
    notModified: false
  };
}

test("a stale snapshot cannot overwrite a newer streamed delta", () => {
  const snapshot = detailWithItems([{ id: "message-1", type: "agentMessage", text: "hel" }]);
  const streamed = applyStreamEvent(createConversationState(snapshot), {
    kind: "notification",
    method: "item/agentMessage/delta",
    params: { turnId: "turn-1", itemId: "message-1", delta: "lo" }
  });

  const merged = mergeConversationState(streamed, snapshot);

  assert.equal(merged.thread.turns.length, 1);
  assert.equal(merged.thread.turns[0].items.length, 1);
  assert.equal(merged.thread.turns[0].items[0].text, "hello");
});

test("active deltas preserve historical turn references in long transcripts", () => {
  const detail = detailWithItems([{ id: "message-199", type: "agentMessage", text: "hel" }]);
  detail.thread.turns = Array.from({ length: 200 }, (_, index) => ({
    id: `turn-${index}`,
    items: [{ id: `message-${index}`, type: "agentMessage", text: index === 199 ? "hel" : `history-${index}` }],
    status: index === 199 ? "inProgress" : "completed",
    error: null,
    startedAt: index + 1,
    completedAt: index === 199 ? null : index + 2,
    durationMs: index === 199 ? null : 1
  }));
  detail.activeTurnId = "turn-199";
  const current = createConversationState(detail);
  const historicalTurn = current.thread.turns[0];
  const activeTurn = current.thread.turns[199];

  const streamed = applyStreamEvent(current, {
    kind: "notification",
    method: "item/agentMessage/delta",
    params: { turnId: "turn-199", itemId: "message-199", delta: "lo" }
  });

  assert.equal(streamed.thread.turns[0], historicalTurn);
  assert.notEqual(streamed.thread.turns[199], activeTurn);
  assert.equal(streamed.thread.turns[199].items[0].text, "hello");
  assert.equal(current.thread.turns[199].items[0].text, "hel");
});

test("starting, completing and hydrating a turn reuse unchanged history and patch rows", () => {
  const detail = detailWithItems([], "completed");
  const history = Array.from({ length: 100 }, (_, index) => ({
    ...detail.thread.turns[0], id: `history-${index}`, startedAt: index + 1,
    items: [{ id: "answer", type: "agentMessage", text: String(index) }]
  }));
  const initial = createConversationState({ ...detail, thread: { ...detail.thread, turns: history } });
  const turn = { ...detail.thread.turns[0], startedAt: 101 };
  let current = initial;
  for (const [method, params] of [
    ["turn/started", { turn: { ...turn, status: "inProgress" } }],
    ["turn/completed", { turn }],
    ["codex-webui/sessionHydrationChunk", { turns: [turn] }]
  ]) {
    current = applyStreamEvent(current, { kind: "notification", method, params });
    assert.equal(current.thread.turns.length, 101);
    assert.ok(initial.thread.turns.every((row, index) => row === current.thread.turns[index]), method);
  }
  const patched = mergeConversationState(current, { ...detail, thread: current.thread }, false);
  assert.ok(patched.thread.turns.every((row, index) => row === current.thread.turns[index]));
});

test("interleaved deltas copy only the affected items and preserve prior state", () => {
  const current = createConversationState(detailWithItems([
    { id: "cmd", type: "commandExecution", aggregatedOutput: "abc", status: "running" },
    { id: "reason", type: "reasoning", summary: ["first"] }
  ]));
  const emit = (state, method, params) => applyStreamEvent(state, {
    kind: "notification", method, params: { turnId: "turn-1", ...params }
  });
  const after = emit(current, "item/commandExecution/outputDelta", { itemId: "cmd", delta: "def" });
  const summary = emit(after, "item/reasoning/summaryTextDelta", { itemId: "reason", summaryIndex: 0, delta: " part" });
  const plan = emit(summary, "item/plan/delta", { itemId: "plan", delta: "later" });
  assert.equal(current.thread.turns[0].items[0].aggregatedOutput, "abc");
  assert.equal(after.thread.turns[0].items[0].aggregatedOutput, "abcdef");
  assert.equal(after.thread.turns[0].items[1], current.thread.turns[0].items[1]);
  assert.deepEqual(after.thread.turns[0].items[1].summary, ["first"]);
  assert.deepEqual(plan.thread.turns[0].items[1].summary, ["first part"]);
  assert.equal(plan.thread.turns[0].items[2].text, "later");
  assert.equal(plan.thread.turns[0].items[0], after.thread.turns[0].items[0]);
  for (const key of ["livePlans", "liveDiffs", "pendingRequests", "hydration"]) {
    assert.equal(plan[key], current[key], key);
  }
});

test("plan and request events never mutate a shared earlier state", () => {
  const initial = createConversationState(detailWithItems([]));
  const plan = applyStreamEvent(initial, {
    kind: "notification", method: "turn/plan/updated", params: { turnId: "turn-1", plan: [{ step: "check" }] }
  });
  const diff = applyStreamEvent(plan, {
    kind: "notification", method: "turn/diff/updated", params: { turnId: "turn-1", diff: "+ added" }
  });
  const request = applyStreamEvent(diff, { kind: "serverRequest", method: "prompt", id: "1", params: {} });
  const done = applyStreamEvent(request, {
    kind: "notification", method: "turn/completed", params: { turnId: "turn-1" }
  });
  assert.deepEqual(initial.livePlans, {});
  assert.equal(plan.livePlans["turn-1"].plan[0].step, "check");
  assert.deepEqual(plan.liveDiffs, {});
  assert.equal(diff.liveDiffs["turn-1"], "+ added");
  assert.deepEqual(diff.pendingRequests, []);
  assert.equal(request.pendingRequests.length, 1);
  assert.deepEqual(done.livePlans, {});
});

test("a snapshot that already contains the delta remains exactly once", () => {
  const completeSnapshot = detailWithItems([{ id: "message-1", type: "agentMessage", text: "hello" }]);
  const current = createConversationState(completeSnapshot);

  const merged = mergeConversationState(current, completeSnapshot);

  assert.equal(merged.thread.turns[0].items.length, 1);
  assert.equal(merged.thread.turns[0].items[0].text, "hello");
});

test("a stale live snapshot cannot reopen a turn completed while the request was in flight", () => {
  const staleSnapshot = detailWithItems([{ id: "message-1", type: "agentMessage", text: "hel" }]);
  let current = applyStreamEvent(createConversationState(staleSnapshot), {
    kind: "notification",
    method: "item/agentMessage/delta",
    params: { turnId: "turn-1", itemId: "message-1", delta: "lo" }
  });
  current = applyStreamEvent(current, {
    kind: "notification",
    method: "turn/completed",
    params: {
      turnId: "turn-1",
      turn: {
        id: "turn-1",
        items: [{ id: "message-1", type: "agentMessage", text: "hello" }],
        status: "completed",
        error: null,
        startedAt: 1,
        completedAt: 2,
        durationMs: 1
      }
    }
  });

  const merged = mergeConversationState(current, staleSnapshot);

  assert.equal(merged.thread.turns.length, 1);
  assert.equal(merged.thread.turns[0].items.length, 1);
  assert.equal(merged.thread.turns[0].items[0].text, "hello");
  assert.equal(merged.thread.turns[0].status, "completed");
  assert.equal(merged.thread.status, "completed");
  assert.equal(merged.activeTurnId, null);
});

test("a stale detail cannot settle a new turn that started after the read", () => {
  const previous = detailWithItems([], "completed");
  const turn = { ...previous.thread.turns[0], id: "new", startedAt: 3, completedAt: null, status: "inProgress" };
  const current = applyStreamEvent(createConversationState(previous), {
    kind: "notification", method: "turn/started", params: { turn }
  });
  const merged = mergeConversationState(current, previous);
  assert.equal(merged.activeTurnId, "new");
  assert.equal(merged.thread.status, "running");
  assert.equal(merged.thread.turns.at(-1).status, "inProgress");
});

test("an authoritative window can name a live turn before its questions reach disk", () => {
  const previous = detailWithItems([], "completed");
  const question = {
    id: "ask", type: "agentMessage", delivery: "async", phase: "final_answer",
    text: "Choose", questions: [{ title: "Choose", options: ["A", "B"] }]
  };
  const current = applyStreamEvent(createConversationState(previous), {
    kind: "notification", method: "turn/started",
    params: { turn: { id: "live", startedAt: 3, status: "inProgress", items: [question] } }
  });
  const live = current.thread.turns.at(-1);
  current.thread.turns.unshift({ ...previous.thread.turns[0], id: "omitted" });
  const snapshot = {
    ...previous, activeTurnId: "live", thread: { ...previous.thread, status: "running" }
  };
  const refreshed = mergeConversationState(current, snapshot, false);
  assert.deepEqual(refreshed.thread.turns.map(turn => turn.id), ["turn-1", "live"]);
  assert.equal(refreshed.thread.turns.at(-1), live);
  assert.equal(refreshed.activeTurnId, live.id);
  assert.equal(getTurnHistoryItems(live).dialogueItems[0].id, "ask");
  const caughtUp = mergeConversationState(refreshed, {
    ...snapshot, thread: { ...snapshot.thread, turns: [...snapshot.thread.turns, { ...live, items: [] }] }
  }, false);
  assert.equal(caughtUp.thread.turns.length, 2);
  assert.equal(caughtUp.thread.turns.at(-1).items[0].id, "ask");
  const rolledBack = mergeConversationState(refreshed, previous, false);
  assert.deepEqual(rolledBack.thread.turns.map(turn => turn.id), ["turn-1"]);
  assert.equal(rolledBack.activeTurnId, null);
});

test("a replayed start does not reopen a completed turn", () => {
  const previous = detailWithItems([], "completed");
  const turn = { ...previous.thread.turns[0], status: "inProgress", completedAt: null };
  const merged = applyStreamEvent(createConversationState(previous), {
    kind: "notification", method: "turn/started", params: { turn }
  });
  assert.equal(merged.activeTurnId, null);
  assert.equal(merged.thread.status, "completed");
});

test("a running status received before turn started keeps an existing conversation non-terminal", () => {
  const current = createConversationState(detailWithItems([], "completed"));

  const running = applyStreamEvent(current, {
    kind: "notification",
    method: "thread/status/changed",
    params: { status: "running" }
  });

  assert.equal(running.thread.status, "running");
  assert.equal(running.thread.turns[0].status, "completed");
  assert.equal(running.activeTurnId, null);
});

test("delayed item events merge content without reopening a completed turn", async (t) => {
  const cases = [
    {
      name: "item started",
      initialItem: { id: "tool-1", type: "dynamicToolCall", tool: "lookup", status: "completed" },
      event: {
        kind: "notification",
        method: "item/started",
        params: {
          turnId: "turn-1",
          item: { id: "tool-1", type: "dynamicToolCall", tool: "lookup", status: "running", title: "Lookup" }
        }
      },
      verify(item) {
        assert.equal(item.title, "Lookup");
      }
    },
    {
      name: "agent delta",
      initialItem: { id: "message-1", type: "agentMessage", text: "hel" },
      event: {
        kind: "notification",
        method: "item/agentMessage/delta",
        params: { turnId: "turn-1", itemId: "message-1", delta: "lo" }
      },
      verify(item) {
        assert.equal(item.text, "hello");
      }
    },
    {
      name: "reasoning delta",
      initialItem: { id: "reasoning-1", type: "reasoning", text: "think" },
      event: {
        kind: "notification",
        method: "item/reasoning/textDelta",
        params: { turnId: "turn-1", itemId: "reasoning-1", delta: "ing" }
      },
      verify(item) {
        assert.equal(item.text, "thinking");
      }
    },
    {
      name: "command delta",
      initialItem: { id: "command-1", type: "commandExecution", command: "echo ok", aggregatedOutput: "o" },
      event: {
        kind: "notification",
        method: "item/commandExecution/outputDelta",
        params: { turnId: "turn-1", itemId: "command-1", delta: "k" }
      },
      verify(item) {
        assert.equal(item.aggregatedOutput, "ok");
      }
    }
  ];

  for (const entry of cases) {
    await t.test(entry.name, () => {
      const current = createConversationState(detailWithItems([entry.initialItem], "completed"));
      const updated = applyStreamEvent(current, entry.event);

      entry.verify(updated.thread.turns[0].items[0]);
      assert.equal(updated.thread.turns[0].status, "completed");
      assert.equal(updated.thread.status, "completed");
      assert.equal(updated.activeTurnId, null);
    });
  }
});

test("item completion without a turn id does not mark the conversation running", () => {
  const current = createConversationState(detailWithItems([], "completed"));

  const updated = applyStreamEvent(current, {
    kind: "notification",
    method: "item/completed",
    params: {
      item: { id: "message-1", type: "agentMessage", text: "done" }
    }
  });

  assert.equal(updated.thread.status, "completed");
  assert.equal(updated.thread.turns[0].status, "completed");
  assert.equal(updated.activeTurnId, null);
});

test("a terminal thread status settles a locally in-progress turn", () => {
  const current = createConversationState(detailWithItems([], "running"));

  const completed = applyStreamEvent(current, {
    kind: "notification",
    method: "thread/status/changed",
    params: { status: "completed" }
  });

  assert.equal(completed.thread.status, "completed");
  assert.equal(completed.thread.turns[0].status, "completed");
  assert.equal(completed.activeTurnId, null);
  assert.ok(completed.thread.turns[0].completedAt);
});

test("snapshot and optimistic user echoes with different ids are deduplicated", () => {
  const current = createConversationState(
    detailWithItems([{ id: "optimistic-user", type: "userMessage", text: "same prompt" }])
  );
  const snapshot = detailWithItems([{ id: "server-user", type: "userMessage", text: "same prompt" }]);

  const merged = mergeConversationState(current, snapshot);

  assert.equal(merged.thread.turns[0].items.length, 1);
  assert.equal(merged.thread.turns[0].items[0].text, "same prompt");
});

test("a sparse item completion preserves loaded tool annotations and result", () => {
  const current = createConversationState(
    detailWithItems([
      {
        id: "tool-1",
        type: "dynamicToolCall",
        tool: "lookup",
        status: "running",
        detailState: "loaded",
        annotations: { audience: ["assistant"] },
        result: { content: [{ type: "text", text: "loaded result" }] }
      }
    ])
  );

  const completed = applyStreamEvent(current, {
    kind: "notification",
    method: "item/completed",
    params: {
      turnId: "turn-1",
      item: {
        id: "tool-1",
        type: "dynamicToolCall",
        status: "completed",
        detailState: "deferred",
        annotations: null
      }
    }
  });

  const item = completed.thread.turns[0].items[0];
  assert.equal(item.status, "completed");
  assert.equal(item.detailState, "loaded");
  assert.deepEqual(item.annotations, { audience: ["assistant"] });
  assert.deepEqual(item.result, { content: [{ type: "text", text: "loaded result" }] });
});

test("hydration chunks merge items into an already streamed turn", () => {
  const current = createConversationState(
    detailWithItems([
      {
        id: "tool-1",
        type: "mcpToolCall",
        tool: "search",
        annotations: { readOnlyHint: true }
      }
    ])
  );

  const hydrated = applyStreamEvent(current, {
    kind: "notification",
    method: "codex-webui/sessionHydrationChunk",
    params: {
      turns: [
        {
          id: "turn-1",
          items: [{ id: "message-1", type: "agentMessage", text: "finished" }],
          status: "completed",
          error: null,
          startedAt: 1,
          completedAt: 2,
          durationMs: 1
        }
      ],
      loadedTurns: 1,
      totalTurns: 1,
      remainingTurns: 0
    }
  });

  assert.deepEqual(
    hydrated.thread.turns[0].items.map((item) => item.id).sort(),
    ["message-1", "tool-1"]
  );
  assert.deepEqual(hydrated.thread.turns[0].items.find((item) => item.id === "tool-1").annotations, {
    readOnlyHint: true
  });
});

test("late turn detail cannot erase a newer streamed tool update", () => {
  const currentTurn = {
    id: "turn-1",
    items: [
      {
        id: "tool-1",
        type: "commandExecution",
        aggregatedOutput: "new output",
        annotations: { source: "stream" },
        status: "completed"
      }
    ],
    status: "completed",
    error: null,
    startedAt: 1,
    completedAt: 3,
    durationMs: 2,
    detailState: "full"
  };
  const staleDetail = {
    ...currentTurn,
    items: [
      {
        id: "tool-1",
        type: "commandExecution",
        aggregatedOutput: "new",
        status: "running"
      }
    ]
  };

  const merged = mergeConversationTurnState(currentTurn, staleDetail);

  assert.equal(merged.items[0].aggregatedOutput, "new output");
  assert.equal(merged.items[0].status, "completed");
  assert.deepEqual(merged.items[0].annotations, { source: "stream" });
});

test("an authoritative snapshot removes absent turns without erasing same-id tool metadata", () => {
  const current = createConversationState(detailWithItems([
    {
      id: "tool-1",
      type: "dynamicToolCall",
      annotations: { source: "stream" },
      result: "loaded"
    }
  ]));
  current.thread.turns.push({
    id: "rolled-back-turn",
    items: [{ id: "old-message", type: "agentMessage", text: "remove me" }],
    status: "completed",
    error: null,
    startedAt: 3,
    completedAt: 4,
    durationMs: 1
  });
  const snapshot = detailWithItems([{ id: "tool-1", type: "dynamicToolCall", detailState: "deferred" }], "completed");

  const merged = mergeConversationState(current, snapshot, false);

  assert.deepEqual(merged.thread.turns.map((turn) => turn.id), ["turn-1"]);
  assert.deepEqual(merged.thread.turns[0].items[0].annotations, { source: "stream" });
  assert.equal(merged.thread.turns[0].items[0].result, "loaded");
});

test("a fully hydrated turn clears its deferred item count", () => {
  const summary = {
    id: "turn-1",
    items: [{ id: "message-1", type: "agentMessage", text: "done" }],
    status: "completed",
    error: null,
    startedAt: 1,
    completedAt: 2,
    durationMs: 1,
    detailState: "summary",
    hiddenItemCount: 2
  };
  const full = {
    ...summary,
    items: [
      { id: "tool-1", type: "dynamicToolCall", tool: "lookup", status: "completed" },
      { id: "message-1", type: "agentMessage", text: "done" }
    ],
    detailState: "full",
    hiddenItemCount: 0
  };

  const merged = mergeConversationTurnState(summary, full);

  assert.equal(merged.detailState, "full");
  assert.equal(merged.hiddenItemCount, 0);
  assert.equal(merged.items.length, 2);
});

test("collapsed history exposes prompts and the final response across current and legacy sessions", () => {
  const prompt = { id: "prompt", type: "userMessage", text: "question" };
  const commentary = { id: "update", type: "agentMessage", phase: "commentary", text: "working" };
  const legacy = { id: "legacy", type: "agentMessage", text: "unphased" };
  const final = { id: "final", type: "agentMessage", phase: "final_answer", text: "answer" };
  const command = { id: "command", type: "commandExecution" };
  const marker = { id: "done", type: "task_complete" };
  const turn = detailWithItems([prompt, commentary, final, legacy, command, marker], "completed").thread.turns[0];
  assert.deepEqual(getTurnHistoryItems(turn), {
    userItems: [prompt], dialogueItems: [prompt], finalAgentItem: final, collapsedItems: [commentary, legacy, command]
  });
  const old = { ...turn, items: [prompt, legacy, commentary] };
  assert.equal(getTurnHistoryItems(old).finalAgentItem, legacy);
  assert.equal(getTurnHistoryItems({ ...old, status: "inProgress" }).finalAgentItem, null);
  assert.deepEqual(getTurnHistoryItems({ ...old, items: [prompt, commentary], status: "interrupted" }).collapsedItems, [commentary]);
});

test("a successful turn exposes the last usable commentary only as a fallback", () => {
  const progress = { id: "progress", type: "agentMessage", phase: "commentary", text: "Checking" };
  const answer = { ...progress, id: "answer", text: "All done." };
  const placeholder = { ...answer, id: "empty", text: "  ", phase: "final_answer" };
  const command = { id: "command", type: "commandExecution" };
  const turn = detailWithItems([progress, command, answer, placeholder], "completed").thread.turns[0];
  for (const status of ["completed", "done", "success"]) {
    const view = getTurnHistoryItems({ ...turn, status });
    assert.equal(view.finalAgentItem, answer);
    assert.deepEqual(view.collapsedItems, [progress, command]);
  }
  for (const status of ["inProgress", "interrupted", "failed", "aborted", "cancelled"]) {
    assert.equal(getTurnHistoryItems({ ...turn, status }).finalAgentItem, null);
  }
  assert.equal(getTurnHistoryItems({ ...turn, completionInferred: true }).finalAgentItem, null);
  assert.equal(getTurnHistoryItems({ ...turn, error: { message: "failed" } }).finalAgentItem, null);
  const real = { ...answer, phase: "final_answer" };
  assert.equal(getTurnHistoryItems({ ...turn, items: [progress, real, placeholder] }).finalAgentItem, real);
});

test("only confirmed turn completion promotes legacy commentary, even for an empty completion notification", () => {
  const answer = { id: "answer", type: "agentMessage", phase: "commentary", text: "Done" };
  const current = createConversationState(detailWithItems([answer]));
  const inferred = applyStreamEvent(current, {
    kind: "notification", method: "thread/status/changed", params: { status: "idle" }
  });
  assert.equal(getTurnHistoryItems(inferred.thread.turns[0]).finalAgentItem, null);
  for (const params of [{ turnId: "turn-1" }, { turn: { id: "turn-1", status: "completed", items: [] } }]) {
    const confirmed = applyStreamEvent(inferred, { kind: "notification", method: "turn/completed", params });
    assert.equal(getTurnHistoryItems(confirmed.thread.turns[0]).finalAgentItem?.text, "Done");
    assert.equal(confirmed.activeTurnId, null);
  }
});

test("an inferred expansion cannot demote a confirmed legacy answer", () => {
  const progress = { id: "progress", type: "agentMessage", phase: "commentary", text: "Checking" };
  const answer = { ...progress, id: "answer", text: "Done" };
  const current = createConversationState(detailWithItems([answer]));
  assert.equal(getTurnHistoryItems(current.thread.turns[0]).finalAgentItem, null);
  for (const status of ["cancelled", "completed"]) {
    const confirmed = applyStreamEvent(current, {
      kind: "notification", method: "turn/completed", params: { turn: { id: "turn-1", status, items: [] } }
    }).thread.turns[0];
    const expanded = mergeConversationTurnState(confirmed, {
      ...confirmed, status: "completed", completionInferred: true, detailState: "full", items: [progress, answer]
    });
    for (const turn of [confirmed, expanded]) {
      assert.equal(getTurnHistoryItems(turn).finalAgentItem?.text ?? null, status === "completed" ? "Done" : null);
    }
  }
});

test("a late native prefix cannot truncate a settled reply with or without a replay id", () => {
  for (const priorId of ["turn-1:agent:17", "native"]) {
    for (const finish of ["item/completed", "turn/completed"]) {
      const reply = { id: priorId, type: "agentMessage", phase: "final_answer", text: "Complete answer" };
      const native = { ...reply, id: "native", text: "Complete" };
      let state = createConversationState(detailWithItems([reply], "completed"));
      const emit = (method, params) => {
        state = applyStreamEvent(state, { kind: "notification", method, params: { turnId: "turn-1", ...params } });
        const view = getTurnHistoryItems(state.thread.turns[0]);
        assert.equal(view.finalAgentItem?.text, reply.text, `${priorId} / ${method}`);
        assert.deepEqual(view.collapsedItems, []);
      };
      emit("item/started", { item: { ...native, text: "" } });
      emit("item/agentMessage/delta", { itemId: native.id, delta: native.text });
      if (finish === "item/completed") emit(finish, { item: native });
      else emit(finish, { turn: { id: "turn-1", status: "completed", items: [native] } });
      emit("item/agentMessage/delta", { itemId: native.id, delta: " answer" });
    }
  }
});

test("a shorter native final replaces an in-flight answer before the next completion read", () => {
  const answer = { id: "native", type: "agentMessage", phase: "final_answer", text: "Done" };
  const draft = { ...answer, text: "A much longer temporary answer" };
  for (const finish of ["item/completed", "turn/completed"]) {
    let state = createConversationState(detailWithItems([]));
    const emit = (method, params) => {
      state = applyStreamEvent(state, { kind: "notification", method, params: { turnId: "turn-1", ...params } });
    };
    emit("item/started", { item: draft });
    emit("item/agentMessage/delta", { itemId: draft.id, delta: " still streaming" });
    if (finish === "item/completed") emit(finish, { item: answer });
    else emit(finish, { turn: { id: "turn-1", status: "completed", items: [answer] } });
    for (const [method, params] of [
      ["item/agentMessage/delta", { itemId: draft.id, delta: " late" }],
      ["item/started", { item: draft }],
      ["item/completed", { item: { ...answer, text: "" } }]
    ]) {
      const view = getTurnHistoryItems(state.thread.turns[0]);
      assert.equal(view.finalAgentItem?.text, answer.text, finish);
      assert.deepEqual(view.collapsedItems, []);
      emit(method, params);
    }
    assert.equal(getTurnHistoryItems(state.thread.turns[0]).finalAgentItem?.text, answer.text);
  }
});

test("an empty final event keeps the streamed text until the reply is confirmed", () => {
  const reply = { id: "answer", type: "agentMessage", phase: "final_answer", lifecycleStatus: "inProgress", text: "Keep me" };
  const state = createConversationState(detailWithItems([reply]));
  const updated = applyStreamEvent(state, {
    kind: "notification", method: "item/completed", params: { turnId: "turn-1", item: { ...reply, text: " " } }
  });
  assert.equal(getTurnHistoryItems(updated.thread.turns[0]).finalAgentItem?.text, reply.text);
});

test("a cached replay answer stays visible while the native prefix catches up before a completion read", () => {
  const replay = { id: "turn-1:agent:17", type: "agentMessage", phase: "final_answer", text: "answer" };
  const current = createConversationState(detailWithItems([replay], "completed"));
  const started = applyStreamEvent(current, {
    kind: "notification", method: "item/started",
    params: { turnId: "turn-1", item: { ...replay, id: "native", text: "" } }
  });
  const partial = applyStreamEvent(started, {
    kind: "notification", method: "item/agentMessage/delta",
    params: { turnId: "turn-1", itemId: "native", delta: "an" }
  });
  for (const state of [started, partial]) {
    const view = getTurnHistoryItems(state.thread.turns[0]);
    assert.equal(view.finalAgentItem?.text, "answer");
    assert.deepEqual(view.collapsedItems, []);
  }
});

test("sparse item events cannot demote a confirmed response to an unknown work item", () => {
  const reply = { id: "native", type: "agentMessage", phase: "final_answer", text: "Done", completionLineage: "final" };
  const current = createConversationState(detailWithItems([reply], "completed"));
  for (const method of ["item/started", "item/completed"]) {
    for (const params of [{ itemId: reply.id }, { item: { id: reply.id, status: "completed" } }]) {
      const updated = applyStreamEvent(current, { kind: "notification", method, params: { turnId: "turn-1", ...params } });
      const view = getTurnHistoryItems(updated.thread.turns[0]);
      assert.equal(view.finalAgentItem?.text, reply.text);
      assert.deepEqual(view.collapsedItems, []);
    }
  }
});

test("late empty or partial native events never displace the replayed answer", () => {
  const replay = { id: "turn-1:agent-complete:100", type: "agentMessage", phase: "final_answer", text: "answer", completionLineage: "line" };
  const native = { id: "native", type: "agentMessage", phase: "final_answer", text: "" };
  let current = createConversationState(detailWithItems([replay], "completed"));
  for (const [method, params] of [
    ["item/started", { item: native }],
    ["item/agentMessage/delta", { itemId: native.id, delta: "ans" }],
    ["item/completed", { item: { ...native, text: "answer" } }]
  ]) {
    current = applyStreamEvent(current, { kind: "notification", method, params: { turnId: "turn-1", ...params } });
    const view = getTurnHistoryItems(current.thread.turns[0]);
    assert.equal(view.finalAgentItem?.text, "answer", method);
    assert.deepEqual(view.collapsedItems, [], method);
  }
  const partial = { ...native, text: "ans" };
  const turn = detailWithItems([partial, replay], "completed").thread.turns[0];
  const merged = mergeConversationTurnState(turn, { ...turn, items: [partial] });
  assert.equal(getTurnHistoryItems(merged).finalAgentItem?.text, "answer");
  assert.equal(merged.items.length, 1);
});

test("the confirmed answer stays outside history for every order of replay, work and idle events", () => {
  const prompt = { id: "u", type: "userMessage", text: "Question" };
  const native = { id: "native", type: "agentMessage", phase: "final_answer" };
  const reply = { ...native, id: "turn-1:agent-complete:123", text: "Correct result", completionLineage: "confirmed" };
  const initial = createConversationState(detailWithItems([prompt]));
  const snapshot = (items) => (state) => {
    const incoming = detailWithItems(items, "completed").thread.turns[0];
    const turn = mergeConversationTurnState(state.thread.turns[0], incoming);
    return { ...state, thread: { ...state.thread, turns: [turn] } };
  };
  const notify = (method, params) => (state) => applyStreamEvent(state, {
    kind: "notification", method, params: { turnId: "turn-1", ...params }
  });
  const events = {
    confirm: snapshot([reply]),
    expand: snapshot([prompt, { ...native, id: "old", text: "An earlier answer" }, { id: "work", type: "commandExecution" }]),
    start: notify("item/started", { item: { ...native, text: "" } }),
    delta: notify("item/agentMessage/delta", { itemId: native.id, delta: "Correct" }),
    finish: notify("item/completed", { item: { ...native, text: reply.text } }),
    progress: notify("item/completed", { item: { id: "late", type: "agentMessage", phase: "commentary", text: "Progress" } }),
    settle: notify("turn/completed", {}),
    idle: notify("thread/status/changed", { status: "idle" })
  };

  // Check every prefix after confirmation so a temporary disappearance fails
  // even when another notification would eventually repair the answer.
  function replay(state, remaining, order) {
    for (const name of remaining) {
      const next = events[name](state);
      const path = [...order, name];
      if (path.includes("confirm")) {
        const turn = next.thread.turns[0];
        const view = getTurnHistoryItems(turn);
        const trace = path.join(" -> ");
        assert.equal(view.finalAgentItem?.text, reply.text, trace);
        assert.equal(view.finalAgentItem?.completionLineage, reply.completionLineage, trace);
        assert.equal(view.userItems.length, 1, trace);
        assert.equal(view.collapsedItems.some((item) => item.text === reply.text), false, trace);
        assert.equal(new Set(turn.items.map((item) => item.id)).size, turn.items.length, trace);
      }
      replay(next, remaining.filter((key) => key !== name), path);
    }
  }
  replay(initial, Object.keys(events), []);
  assert.equal(initial.thread.turns[0].items.length, 1);
});

test("replayed deltas and stale snapshots cannot append to or replace a confirmed reply under its native id", () => {
  const item = { id: "native", type: "agentMessage", phase: "final_answer", text: "Done" };
  const replay = { ...item, id: "turn-1:agent:80", completionLineage: "confirmed" };
  const current = createConversationState(detailWithItems([replay], "completed"));
  const confirmed = applyStreamEvent(current, {
    kind: "notification", method: "item/completed", params: { turnId: "turn-1", item }
  });
  assert.equal(confirmed.thread.turns[0].items[0].id, item.id);
  const repeated = applyStreamEvent(confirmed, {
    kind: "notification", method: "item/agentMessage/delta",
    params: { turnId: "turn-1", itemId: item.id, delta: "one" }
  });
  const stale = mergeConversationState(confirmed, detailWithItems([
    { ...item, text: "Still waiting for the task" }
  ], "completed"));
  for (const snapshot of [repeated, stale]) {
    assert.equal(getTurnHistoryItems(snapshot.thread.turns[0]).finalAgentItem.text, "Done");
  }
});

test("a corrected completion can shorten a reply and invalidates its previous translation", () => {
  const final = { id: "native", type: "agentMessage", phase: "final_answer", text: "Done", completionLineage: "new" };
  const previous = {
    ...final, text: "아직 작업 중입니다", originalText: "This is an earlier answer", completionLineage: "old",
    languageBridgeTranslated: true, languageBridgeOutputLanguage: "Korean"
  };
  const current = createConversationState(detailWithItems([previous], "completed"));
  const corrected = mergeConversationState(current, detailWithItems([final], "completed"));
  const delayed = applyStreamEvent(corrected, {
    kind: "notification", method: "codex-webui/languageBridgeResponseTranslated",
    params: { turnId: "turn-1", itemId: final.id, originalText: previous.originalText, text: previous.text, language: "Korean" }
  });
  for (const snapshot of [corrected, delayed]) {
    const reply = getTurnHistoryItems(snapshot.thread.turns[0]).finalAgentItem;
    assert.equal(reply.text, final.text);
    assert.equal(reply.completionLineage, final.completionLineage);
    assert.equal(reply.originalText, undefined);
    assert.ok(!reply.languageBridgeTranslated);
  }
});

test("a delayed translated snapshot cannot overwrite the corrected original under the same id", () => {
  const reply = { id: "native", type: "agentMessage", phase: "final_answer", text: "Done", completionLineage: "new" };
  const previous = {
    id: reply.id, type: "agentMessage", phase: "final_answer", text: "예전 번역",
    languageBridgeTranslated: true, originalText: "Old answer", languageBridgeOutputLanguage: "Korean"
  };
  const current = createConversationState(detailWithItems([reply], "completed"));
  const delayed = mergeConversationState(current, detailWithItems([previous], "completed"));
  const final = getTurnHistoryItems(delayed.thread.turns[0]).finalAgentItem;
  assert.equal(final.text, reply.text);
  assert.equal(final.completionLineage, reply.completionLineage);
  assert.equal(final.originalText, undefined);
  assert.ok(!final.languageBridgeTranslated);
});

test("an older expansion cannot restore the previous completion over a corrected answer with a new id", () => {
  const earlier = { id: "old", type: "agentMessage", phase: "final_answer", text: "Earlier" };
  const corrected = { ...earlier, id: "new", text: "Corrected", completionLineage: "second" };
  const turn = detailWithItems([{ ...earlier, completionLineage: "first" }], "completed").thread.turns[0];
  const confirmed = mergeConversationTurnState(turn, { ...turn, items: [corrected] });
  const progress = { id: "progress", type: "agentMessage", phase: "commentary", text: "Checking" };
  const expanded = mergeConversationTurnState(confirmed, { ...turn, detailState: "full", items: [progress, earlier] });
  for (const snapshot of [confirmed, expanded]) {
    const view = getTurnHistoryItems(snapshot);
    assert.equal(view.finalAgentItem?.id, corrected.id);
    assert.deepEqual(view.collapsedItems.filter((item) => item.phase === "final_answer").map((item) => item.id), [earlier.id]);
  }
});

test("the confirmed answer wins over a later stale row and survives expansion with stale phases", () => {
  const answer = { id: "one", type: "agentMessage", phase: "commentary", text: "Correct answer" };
  const old = { id: "two", type: "agentMessage", phase: "final_answer", text: "Earlier answer" };
  const turn = detailWithItems([answer, old], "completed").thread.turns[0];
  const final = { ...answer, phase: "final_answer", completionLineage: "canonical" };
  const confirmed = mergeConversationTurnState(turn, { ...turn, items: [final] });
  const expanded = mergeConversationTurnState(confirmed, { ...turn, detailState: "full" });
  for (const snapshot of [confirmed, expanded]) {
    const view = getTurnHistoryItems(snapshot);
    assert.equal(view.finalAgentItem?.id, "one");
    assert.deepEqual(view.collapsedItems.map((item) => item.id), ["two"]);
  }
  const withPhase = { ...answer, phase: "final_answer" };
  const merged = mergeConversationTurnState({ ...turn, items: [withPhase] }, { ...turn, items: [answer] });
  assert.equal(getTurnHistoryItems(merged).finalAgentItem?.phase, "final_answer");
});

test("native, legacy and multi-part replies are normalized before choosing the visible response", () => {
  for (const item of [
    { type: "agent_message", message: "done" },
    { type: "assistantMessage", value: "done" },
    { type: "assistant_message", text: "", content: [{ type: "output_text", text: "done" }] }
  ]) {
    const reply = { ...item, id: "reply", phase: "final_answer" };
    const initial = createConversationState(detailWithItems([reply]));
    const live = applyStreamEvent(createConversationState(detailWithItems([])), {
      kind: "notification", method: "item/completed", params: { turnId: "turn-1", item: reply }
    });
    for (const state of [initial, live]) {
      const view = getTurnHistoryItems(state.thread.turns[0]);
      assert.equal(view.finalAgentItem?.text, "done");
      assert.equal(view.finalAgentItem?.type, "agentMessage");
    }
  }
});

test("translated answers stay visible across native and replay ids even when shorter than the original", () => {
  const originalText = "Here is the final response in English.";
  const text = "확인했습니다.";
  const native = { id: "native", type: "agentMessage", phase: "final_answer", text: originalText };
  const replay = { ...native, id: "turn-1:agent:100", completionLineage: "confirmed" };
  const progress = { ...native, id: "progress", phase: "commentary" };
  for (const answer of [native, replay]) {
    const current = createConversationState(detailWithItems([progress, answer], "completed"));
    const translated = applyStreamEvent(current, {
      kind: "notification", method: "codex-webui/languageBridgeResponseTranslated",
      params: { turnId: "turn-1", itemId: native.id, originalText, text, language: "Korean" }
    });
    const refreshed = mergeConversationState(translated, detailWithItems([replay], "completed"));
    for (const state of [translated, refreshed]) {
      const view = getTurnHistoryItems(state.thread.turns[0]);
      assert.equal(view.finalAgentItem?.text, text);
      assert.equal(view.finalAgentItem?.originalText, originalText);
      assert.deepEqual(view.collapsedItems.map((item) => item.id), ["progress"]);
    }
  }
});

test("history refreshes merge a streamed final and its rollout row without swallowing equal commentary", () => {
  const commentary = { id: "update", type: "agentMessage", phase: "commentary", text: "answer" };
  const streamed = { id: "native", type: "agentMessage", phase: "final_answer", text: "ans" };
  const current = createConversationState(detailWithItems([commentary, streamed]));
  const replay = { id: "turn-1:agent:42", type: "agentMessage", phase: "final_answer", text: "answer" };
  const merged = mergeConversationState(current, detailWithItems([replay], "completed"));
  const view = getTurnHistoryItems(merged.thread.turns[0]);

  assert.equal(view.finalAgentItem.text, "answer");
  assert.deepEqual(view.collapsedItems.map((item) => item.id), ["update"]);

  const expanded = mergeConversationTurnState(merged.thread.turns[0], {
    ...merged.thread.turns[0], detailState: "full", items: [commentary, { ...replay, phase: null }]
  });
  assert.equal(getTurnHistoryItems(expanded).finalAgentItem.phase, "final_answer");
  assert.deepEqual(getTurnHistoryItems(expanded).collapsedItems.map((item) => item.id), ["update"]);
});

test("late native completion reconciles a cached rollout answer even after its native placeholder arrived", () => {
  const replay = { id: "turn-1:agent-complete:100", type: "agentMessage", phase: "final_answer", text: "answer" };
  let current = createConversationState(detailWithItems([replay], "completed"));
  for (const [method, text] of [["item/started", ""], ["item/completed", "answer"]]) {
    current = applyStreamEvent(current, { kind: "notification", method, params: {
      turnId: "turn-1", item: { id: "native", type: "agentMessage", phase: "final_answer", text }
    }});
  }
  assert.deepEqual(current.thread.turns[0].items.map((item) => item.id), ["native"]);
  assert.equal(getTurnHistoryItems(current.thread.turns[0]).finalAgentItem.text, "answer");
});

test("a distinct final from the completion tail stays outside history and replaces only a proven alias", () => {
  const old = { id: "native-1", type: "agentMessage", phase: "final_answer", text: "first answer" };
  const final = { id: "turn-1:agent:42", type: "agentMessage", text: "corrected answer", completionLineage: "turn-1:final-agent:hash" };
  const current = detailWithItems([old], "completed").thread.turns[0];
  const merged = mergeConversationTurnState(current, { ...current, items: [final] });
  assert.equal(getTurnHistoryItems(merged).finalAgentItem.text, "corrected answer");
  assert.deepEqual(getTurnHistoryItems(merged).collapsedItems.map((item) => item.text), ["first answer"]);
});

test("completion lineage identifies a legacy final while equal authored messages retain their own ids", () => {
  const legacy = { id: "turn-1:agent:42", type: "agentMessage", text: "answer", completionLineage: "turn-1:final-agent:hash" };
  const commentary = { id: "commentary", type: "agentMessage", phase: "commentary", text: "answer" };
  const current = detailWithItems([commentary], "completed").thread.turns[0];
  const merged = mergeConversationTurnState(current, { ...current, items: [legacy] });
  const view = getTurnHistoryItems(merged);
  assert.equal(view.finalAgentItem.id, legacy.id);
  assert.deepEqual(view.collapsedItems.map((item) => item.id), ["commentary"]);

  const another = { id: "native-other", type: "agentMessage", text: "answer" };
  const both = mergeConversationTurnState(merged, { ...merged, items: [another, legacy] });
  assert.deepEqual(getTurnHistoryItems(both).collapsedItems.map((item) => item.id), ["native-other", "commentary"]);
});

test("collapsed refreshes retain pending live history and reuse previously expanded rows", () => {
  const turn = detailWithItems([]).thread.turns[0];
  const summary = { ...turn, detailState: "summary", hiddenItemCount: 2 };
  assert.equal(mergeConversationTurnState(summary, summary).hiddenItemCount, 2);
  const full = { ...turn, detailState: "full", hiddenItemCount: 0, items: [
    { id: "one", type: "commandExecution" }, { id: "two", type: "commandExecution" }
  ] };
  const refreshed = mergeConversationTurnState(full, summary);
  assert.equal(refreshed.hiddenItemCount, 0);
  assert.equal(refreshed.detailState, "full");

  const newer = mergeConversationTurnState(full, { ...summary, hiddenItemCount: 3 });
  assert.equal(newer.hiddenItemCount, 3);
  assert.equal(newer.detailState, "summary");
});

test("deferred tool headers preserve string commands and previously requested file contents", () => {
  const file = { id: "file", type: "fileChange", detailState: "loaded", changes: [{ path: "app.ts", diff: "+line" }] };
  const command = { id: "shell", type: "commandExecution", command: "pwd", aggregatedOutput: "/tmp" };
  const current = detailWithItems([command, file]).thread.turns[0];
  const merged = mergeConversationTurnState(current, { ...current, items: [
    { id: "shell", type: "commandExecution", detailState: "deferred" },
    { id: "file", type: "fileChange", detailState: "deferred", changes: [{ path: "app.ts" }] }
  ] });
  assert.equal(merged.items[0].command, "pwd");
  assert.equal(merged.items[0].aggregatedOutput, "/tmp");
  assert.deepEqual(merged.items[1].changes, file.changes);
});

test("truncated command snapshots retain the complete command line for string and argv representations", () => {
  for (const [command, partial] of [
    ["git status --short", "git"],
    [["git", "status", "--short"], ["git"]],
    [["bash", "-c", "printf 'long content'"], ["bash", "-c", "printf"]],
    ["git status --short", ["git"]],
    [["git", "status", "--short"], "git"]
  ]) {
    const item = { id: "shell", type: "commandExecution", command };
    const current = detailWithItems([item]).thread.turns[0];
    const merged = mergeConversationTurnState(current, { ...current, items: [{ ...item, command: partial }] });
    assert.deepEqual(merged.items[0].command, command);
  }
});

test("response-only shell calls display their saved function result until native output is available", () => {
  const command = { id: "call", type: "commandExecution", aggregatedOutput: "", result: "first line\nsecond line\n" };
  assert.equal(getCommandOutput(command), "first line\nsecond line\n");
  assert.equal(getCommandOutput({ ...command, aggregatedOutput: "native output" }), "native output");
  assert.equal(getCommandOutput({ ...command, result: { content: [
    { type: "output_text", text: "first" }, { type: "input_image", image_url: "skip" }, { type: "text", text: "second" }
  ] } }), "first\nsecond");
  assert.equal(getCommandOutput({ ...command, result: null }), "");
});

test("async question sets and progress messages stay visible without taking the final answer slot", () => {
  const prompt = { id: "p", type: "userMessage", text: "Build it" };
  const question = { id: "call", type: "agentMessage", delivery: "async", phase: "final_answer",
    text: "Which theme?", questions: [{ title: "Which theme?", options: ["Dark", "Light"] }] };
  const progress = { id: "progress", type: "agent_message", delivery: "async", phase: "final_answer", text: "Checking" };
  const real = { id: "final", type: "agentMessage", phase: "final_answer", text: "Which theme?" };
  let state = createConversationState(detailWithItems([prompt]));
  const emit = (method, item) => {
    state = applyStreamEvent(state, { kind: "notification", method, params: { turnId: "turn-1", item } });
    return getTurnHistoryItems(state.thread.turns[0]);
  };
  assert.equal(emit("item/started", question).finalAgentItem, null);
  const view = emit("item/completed", { ...question, delivery: null, questions: null });
  assert.deepEqual(view.dialogueItems.map(item => item.id), ["p", "call"]);
  assert.deepEqual(view.dialogueItems[1].questions, question.questions);
  assert.equal(view.finalAgentItem, null);
  assert.deepEqual(view.collapsedItems, []);
  emit("item/completed", real);
  const after = emit("item/completed", progress);
  assert.deepEqual(after.dialogueItems.map(item => item.id), ["p", "call", "progress"]);
  assert.deepEqual(after.userItems.map(item => item.id), ["p"]);
  assert.equal(after.finalAgentItem.id, "final");
  assert.deepEqual(after.collapsedItems, []);
  for (const phase of ["commentary", "final_answer", null]) {
    const old = getTurnHistoryItems({ ...state.thread.turns[0], status: "completed",
      items: [{ ...question, delivery: null, phase, text: "" }, { ...progress, phase }] });
    assert.equal(old.finalAgentItem, null);
    assert.equal(old.dialogueItems.length, 2);
    assert.deepEqual(old.collapsedItems, []);
  }
});

test("native async IDs win over synthetic replay IDs without merging two independent calls", () => {
  const first = { id: "call-a", type: "agentMessage", delivery: "async",
    questions: [{ title: "Which?", options: null }], text: "Which?", phase: "final_answer" };
  const second = { ...first, id: "call-b" };
  const replay = { ...first, id: "turn-1:agent:19", questions: [{ title: "Which?" }] };
  for (const [left, right] of [[first, replay], [replay, first]]) {
    const state = mergeConversationState(createConversationState(detailWithItems([left])), detailWithItems([right]));
    assert.deepEqual(state.thread.turns[0].items.map(item => item.id), ["call-a"]);
    assert.equal(state.thread.turns[0].items[0].asyncMessageAlias, left === replay ? replay.id : undefined);
    const updated = applyStreamEvent(state, { kind: "notification", method: "item/completed",
      params: { turnId: "turn-1", item: second } });
    assert.deepEqual(updated.thread.turns[0].items.map(item => item.id), ["call-a","call-b"]);
  }
});

test("async placeholders promote a replay once without exposing blank messages or rekeying a native row", () => {
  const call = { id: "call-a", type: "agentMessage", delivery: "async", phase: "final_answer",
    text: "Choose", questions: [{ title: "Choose", options: ["A", "B"] }] };
  const replay = { ...call, id: "turn-1:agent:17" };
  const second = { ...call, id: "call-b" };
  for (const [first, next] of [[replay, call], [call, replay]]) {
    const alias = first === replay ? replay.id : undefined;
    for (const method of ["item/completed", "snapshot"]) {
      for (const delivery of [null, "async"]) {
        const blank = { ...next, text: "", delivery, questions: null };
        const initial = createConversationState(detailWithItems([first, second]));
        const notify = (state, method, item) => applyStreamEvent(state, {
          kind: "notification", method, params: { turnId: "turn-1", item }
        });
        const started = notify(initial, "item/started", blank);
        const pending = getTurnHistoryItems(started.thread.turns[0]);
        assert.deepEqual(pending.dialogueItems.map(item => item.id), [first.id, second.id]);
        assert.deepEqual(pending.collapsedItems, []);
        let state = method === "snapshot"
          ? mergeConversationState(started, detailWithItems([next, second]))
          : notify(started, method, next);
        for (const refresh of [null, call, replay]) {
          if (refresh) state = mergeConversationState(state, detailWithItems([refresh, second]));
          const turn = state.thread.turns[0];
          assert.deepEqual(turn.items.map(item => item.id), [call.id, second.id]);
          assert.equal(turn.items[0].asyncMessageAlias, alias);
          assert.equal(turn.items[1].asyncMessageAlias, undefined);
          assert.deepEqual(turn.items[0].questions, call.questions);
          assert.equal(getTurnHistoryItems(turn).finalAgentItem, null);
        }
        assert.equal(initial.thread.turns[0].items[0].id, first.id);
      }
    }
  }
});

test("a sparse async completion cannot consume a matching authoritative final answer", () => {
  const question = { id: "call", type: "agentMessage", delivery: "async", phase: "final_answer",
    text: "Which?", questions: [{ title: "Which?" }] };
  const final = { id: "turn-1:agent:20", type: "agentMessage", phase: "final_answer",
    text: "Which?", completionLineage: "confirmed" };
  const sparse = { ...question, delivery: null, questions: null };
  const state = createConversationState(detailWithItems([question, final], "completed"));
  for (const merged of [
    mergeConversationState(state, detailWithItems([sparse], "completed")),
    applyStreamEvent(state, { kind: "notification", method: "item/completed",
      params: { turnId: "turn-1", item: sparse } })
  ]) {
    const history = getTurnHistoryItems(merged.thread.turns[0]);
    assert.equal(history.finalAgentItem?.id, final.id);
    assert.deepEqual(history.dialogueItems.map(item => item.id), [question.id]);
    assert.equal(history.dialogueItems[0].completionLineage, undefined);
  }
});

test("a partial completion keeps earlier async questions before their replies across user ID changes", () => {
  const prompt = { id: "prompt", type: "userMessage", text: "Build" };
  const question = { id: "call", type: "agentMessage", delivery: "async", questions: [{ title: "Theme?" }] };
  const reply = { id: "reply", type: "userMessage", content: [{ type: "text", text: "Dark" }] };
  const replay = { ...reply, id: "turn-1:user:80", text: "Dark" };
  const final = { id: "final", type: "agentMessage", phase: "final_answer", text: "Done", completionLineage: "confirmed" };
  const before = detailWithItems([prompt, question, reply]).thread.turns[0];
  for (const items of [[reply, final], [prompt, replay, final], [replay, final]]) {
    const merged = mergeConversationTurnState(before, detailWithItems(items, "completed").thread.turns[0]);
    const view = getTurnHistoryItems(merged);
    assert.deepEqual(view.dialogueItems.map(item => item.id), [prompt.id, question.id, items.at(-2).id]);
    assert.equal(view.finalAgentItem.id, final.id);
    assert.deepEqual(view.collapsedItems, []);
  }
});

test("replaying a user message with text also present in content produces a single user bubble", () => {
  const text = { type: "text", text: "A" };
  const native = { id: "native", type: "userMessage", content: [text] };
  const replay = { ...native, id: "replay", text: "A" };
  const repeated = { ...native, id: "repeat", content: [text, text] };
  for (const [left, right] of [[native, replay], [replay, native]]) {
    const before = detailWithItems([left]).thread.turns[0];
    const after = detailWithItems([right, repeated]).thread.turns[0];
    assert.deepEqual(getTurnHistoryItems(mergeConversationTurnState(before, after)).userItems.map(item => item.id),
      [right.id, repeated.id]);
  }
});

test("resolving a numeric user input request removes only its matching pending question", () => {
  let state = createConversationState(detailWithItems([]));
  for (const id of ["42","43"]) {
    state = applyStreamEvent(state, { kind: "serverRequest", method: "item/tool/requestUserInput", id, params: { isBlocking: false } });
  }
  state = applyStreamEvent(state, { kind: "notification", method: "serverRequest/resolved", params: { request_id: 42 } });
  assert.deepEqual(state.pendingRequests.map(q => q.id), ["43"]);
  assert.equal(state.thread.status, "running");
});

test("equal async questions from two clients reconcile once per call with stable indices", () => {
  const calls = Array.from({ length: 60 }, (_, index) => ({
    id: "call-" + index, type: "agentMessage", delivery: "async", phase: "final_answer",
    questions: [{ options: ["A", "B"], title: "Choose" }]
  }));
  const replays = calls.map((item, index) => ({
    ...item, id: "turn-1:agent:" + index, questions: [{ title: "Choose", options: ["A", "B"] }]
  }));
  for (const [left, right] of [[calls, replays], [replays, calls]]) {
    const state = mergeConversationState(createConversationState(detailWithItems(left)), detailWithItems(right));
    assert.deepEqual(state.thread.turns[0].items.map(item => item.id), calls.map(item => item.id));
    assert.deepEqual(state.thread.turns[0].items.map(item => item.asyncMessageAlias),
      replays.map(item => left === replays ? item.id : undefined));
    if (left === replays) {
      const subset = mergeConversationState(state, detailWithItems([{ ...replays[23], text: "Refreshed" }]));
      const changed = subset.thread.turns[0].items.filter(item => item.text === "Refreshed");
      assert.deepEqual(changed.map(item => item.id), [calls[23].id]);
      assert.equal(changed[0].asyncMessageAlias, replays[23].id);
    }
  }
});

test("a sparse refresh cannot reclassify a known child or erase a more recent preview", () => {
  const marked = detailWithItems([]);
  Object.assign(marked.thread, { isSubagent: true, updatedAt: 100, name: "Scout", preview: "Explore the workspace" });
  const state = mergeConversationState(createConversationState(marked), detailWithItems([]));
  assert.equal(state.thread.isSubagent, true);
  assert.equal(state.thread.name, "Scout");
  assert.equal(state.thread.preview, "Explore the workspace");
});
