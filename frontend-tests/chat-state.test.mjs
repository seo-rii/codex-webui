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
    userItems: [prompt], finalAgentItem: final, collapsedItems: [commentary, legacy, command]
  });
  const old = { ...turn, items: [prompt, legacy, commentary] };
  assert.equal(getTurnHistoryItems(old).finalAgentItem, legacy);
  assert.equal(getTurnHistoryItems({ ...old, status: "inProgress" }).finalAgentItem, null);
  assert.deepEqual(getTurnHistoryItems({ ...old, items: [prompt, commentary], status: "interrupted" }).collapsedItems, [commentary]);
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
