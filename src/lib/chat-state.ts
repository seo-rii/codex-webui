import type { CodexItem, CodexTurn, SessionDetailPayload, StreamEvent } from "$lib/types";

export type ConversationState = SessionDetailPayload & {
  livePlans: Record<string, { explanation: string | null; plan: Array<{ step: string; status: string }> }>;
  liveDiffs: Record<string, string>;
};

export function normalizeSessionStateProfileId(profileId: string | null | undefined) {
  const normalized = typeof profileId === "string" ? profileId.trim() : "";
  return normalized || "default";
}

export function sessionStateKey(sessionId: string, profileId: string | null | undefined) {
  return `${normalizeSessionStateProfileId(profileId)}\u0000${sessionId}`;
}

const internalHistoryItemTypes = new Set([
  "task_complete", "turn_aborted", "turn_started", "turn_completed", "agent_reasoning_section_break"
]);

const terminalHistoryStatuses = new Set([
  "completed", "done", "success", "failed", "error", "systemError", "interrupted", "cancelled", "canceled", "aborted"
]);

function hasAsyncQuestions(item: CodexItem) {
  return Array.isArray(item.questions) && item.questions.length > 0;
}

// Both async tools emit phase=final_answer while the turn keeps running.
export function isAsyncAgentMessage(item: CodexItem) {
  return (item.delivery === "async" || hasAsyncQuestions(item))
    && normalizeItemTypeName(item.type) === "agentMessage";
}

function isExplicitFinal(item: CodexItem) {
  return !isAsyncAgentMessage(item) &&
    (item.phase === "final_answer" || item.phase === "finalAnswer" || Boolean(item.completionLineage));
}

function hasMessageText(item: CodexItem) {
  return typeof item.text === "string" && item.text.trim().length > 0;
}

function originalMessageText(item: CodexItem) {
  const text = item.languageBridgeTranslated ? item.originalText : item.text;
  return typeof text === "string" ? text.trim() : "";
}

function finalAgentMessage(items: CodexItem[], allowUnphased: boolean, exceptId?: string) {
  let legacy: CodexItem | null = null;
  let explicit: CodexItem | null = null;
  for (let index = items.length - 1; index >= 0; index -= 1) {
    const item = items[index];
    if ((exceptId !== undefined && item.id === exceptId) || normalizeItemTypeName(item.type) !== "agentMessage" ||
        isAsyncAgentMessage(item) || !hasMessageText(item)) continue;
    // A completion read identifies the answer even when a late native event
    // or an older expanded history places another agent row after it.
    if (item.completionLineage) return item;
    if (isExplicitFinal(item)) {
      if (!allowUnphased) return item;
      // During reconnect the cached complete reply can precede a second,
      // still-streaming native row for the same response.
      if (!explicit || (explicit.lifecycleStatus === "inProgress" && item.lifecycleStatus !== "inProgress")) {
        explicit = item;
      }
    }
    if (allowUnphased && !item.phase && !legacy) legacy = item;
  }
  return explicit ?? legacy;
}

export function getTurnHistoryItems(turn: CodexTurn) {
  let finalAgentItem = finalAgentMessage(turn.items, terminalHistoryStatuses.has(turn.status));
  if (!finalAgentItem && !turn.error && !turn.completionInferred &&
      (turn.status === "completed" || turn.status === "done" || turn.status === "success")) {
    // Some older clients only sent commentary, even for the last reply.
    finalAgentItem = turn.items.findLast((item) =>
      normalizeItemTypeName(item.type) === "agentMessage" && item.phase === "commentary" &&
        !isAsyncAgentMessage(item) && hasMessageText(item)
    ) ?? null;
  }
  const userItems: CodexItem[] = [];
  let dialogueItems: CodexItem[] | null = null;
  const collapsedItems: CodexItem[] = [];
  for (const item of turn.items) {
    const type = normalizeItemTypeName(item.type);
    if (type === "userMessage") {
      userItems.push(item);
      dialogueItems?.push(item);
    } else if (isAsyncAgentMessage(item)) {
      if (!hasMessageText(item) && !hasAsyncQuestions(item)) continue;
      dialogueItems ??= [...userItems];
      dialogueItems.push(item);
    } else if (item !== finalAgentItem && !internalHistoryItemTypes.has(type)) {
      if (type === "agentMessage") {
        if (!hasMessageText(item)) continue;
        if (finalAgentItem && (finalAgentItem.completionLineage || item.lifecycleStatus === "inProgress") &&
            !item.completionLineage && isExplicitFinal(item) &&
            originalMessageText(finalAgentItem).startsWith(originalMessageText(item))) continue;
      }
      collapsedItems.push(item);
    }
  }
  return { userItems, dialogueItems: dialogueItems ?? userItems, finalAgentItem, collapsedItems };
}

function normalizeItem(item: CodexItem): CodexItem {
  const normalized: CodexItem = { ...item, type: normalizeItemTypeName(item.type) };
  if (normalized.type === "agentMessage" && !hasMessageText(item)) {
    const nonempty = (value: unknown): value is string => typeof value === "string" && Boolean(value.trim());
    const text = [item.message, item.value].find(nonempty) ?? (Array.isArray(item.content)
      ? item.content.map((part) => [part, part?.text, part?.content, part?.value].find(nonempty)).filter(Boolean).join("\n\n")
      : "");
    if (text) normalized.text = text;
  }
  return normalized;
}

function cloneTurn(turn: CodexTurn): CodexTurn {
  return {
    ...turn,
    items: turn.items.map(normalizeItem)
  };
}

function normalizeItemTypeName(itemType: string) {
  if (itemType === "agent_message" || itemType === "assistant_message" || itemType === "assistantMessage") {
    return "agentMessage";
  }
  if (itemType === "user_message") {
    return "userMessage";
  }
  if (itemType === "command_execution") {
    return "commandExecution";
  }
  if (itemType === "file_change") {
    return "fileChange";
  }
  if (itemType === "mcp_tool_call") {
    return "mcpToolCall";
  }
  if (itemType === "dynamic_tool_call") {
    return "dynamicToolCall";
  }
  if (itemType === "web_search") {
    return "webSearch";
  }
  if (itemType === "context_compaction") {
    return "contextCompaction";
  }
  if (itemType === "image_generation") {
    return "imageGeneration";
  }
  if (itemType === "collab_agent_tool_call") {
    return "collabAgentToolCall";
  }
  return itemType;
}

function isContextCompactionItem(item: CodexItem) {
  return normalizeItemTypeName(item.type) === "contextCompaction";
}

function findContextCompactionItemIndex(items: CodexItem[]) {
  return items.findIndex((item) => isContextCompactionItem(item));
}

function ensureTurn(state: ConversationState, turnId: string, seed?: Partial<CodexTurn>) {
  const currentTurns = state.thread.turns;
  let index = currentTurns.length > 0 && currentTurns[currentTurns.length - 1].id === turnId
    ? currentTurns.length - 1
    : currentTurns.findIndex((turn) => turn.id === turnId);
  const turns = [...currentTurns];
  if (index === -1) {
    turns.push({
      id: turnId,
      items: [],
      status: "inProgress",
      error: null,
      startedAt: null,
      completedAt: null,
      durationMs: null,
      ...seed
    });
    index = turns.length - 1;
  } else {
    turns[index] = { ...turns[index] };
  }
  return {
    turns,
    turn: turns[index],
    index
  };
}

function alignFinalMessageId(turn: CodexTurn, incoming: CodexItem[], final: CodexItem | null) {
  if (!final) return turn.items;
  const alias = finalAgentMessage(turn.items, true, final.id);
  if (!alias || incoming.some((item) => item.id === alias.id)) return turn.items;

  // Local replay assigns byte-offset ids. The native stream identifies the same
  // response with a different id, including when a late completion follows a refresh.
  const fromReplay = (item: CodexItem) =>
    item.completionLineage || item.id.startsWith(`${turn.id}:agent:`) || item.id.startsWith(`${turn.id}:agent-complete:`);
  if (!fromReplay(alias) && !fromReplay(final)) return turn.items;
  const text = originalMessageText(final);
  const previous = originalMessageText(alias);
  const sameLineage = final.completionLineage && final.completionLineage === alias.completionLineage;
  const canBePartial = turn.status === "inProgress" || (isExplicitFinal(alias) && isExplicitFinal(final));
  const sameText = previous && text && (text === previous ||
    (canBePartial && (text.startsWith(previous) || previous.startsWith(text))));
  if (!sameLineage && !sameText) return turn.items;

  // A sparse native completion may omit delivery and questions. Its known
  // identity still prevents it from absorbing a matching final answer.
  const existing = turn.items.find((item) => item.id === final.id);
  if (existing && isAsyncAgentMessage(existing)) return turn.items;

  // The native placeholder may already exist. Carry the replay's complete
  // text and provenance across the ID change before dropping that row.
  if (!existing) return turn.items.map((item) => item === alias ? { ...item, id: final.id } : item);
  return turn.items.filter((item) => item !== alias).map((item) => item === existing ? mergeItem(alias, item, turn) : item);
}

// An event_msg-only replay can precede the real call ID. Match each such
// placeholder once, never two real calls asking an identical question.
function alignAsyncMessageIds(turn: CodexTurn, incoming: CodexItem[]) {
  if (!incoming.some(isAsyncAgentMessage)) return { oldRows: turn.items, newRows: incoming };
  const synthetic = (item: CodexItem) => item.id.startsWith(`${turn.id}:agent:`);
  const signature = (item: CodexItem) => {
    if (Array.isArray(item.questions) && item.questions.length) {
      return JSON.stringify(item.questions.map(q => [q?.title, q?.options ?? null]));
    }
    return hasMessageText(item) ? `text:${item.text}` : null;
  };
  const oldIndices = new Map<string, number>();
  const incomingIds = new Set(incoming.map(row => row.id));
  const native = new Map<string, number[]>();
  const replay = new Map<string, number[]>();
  const aliases = new Map<string, number>();
  for (let i = turn.items.length - 1; i >= 0; i--) {
    const row = turn.items[i];
    oldIndices.set(row.id, i);
    if (!isAsyncAgentMessage(row) || incomingIds.has(row.id)) continue;
    if (typeof row.asyncMessageAlias === "string" && incomingIds.has(row.asyncMessageAlias)) {
      aliases.set(row.asyncMessageAlias, i);
      continue;
    }
    const key = signature(row);
    if (!key) continue;
    const candidates = synthetic(row) ? replay : native;
    const matches = candidates.get(key);
    if (matches) matches.push(i);
    else candidates.set(key, [i]);
  }
  let oldRows = turn.items;
  let newRows = incoming;
  const placeholders = new Set<number>();
  for (let i = 0; i < incoming.length; i++) {
    const item = incoming[i];
    if (!isAsyncAgentMessage(item)) continue;
    const existingIndex = oldIndices.get(item.id);
    if (existingIndex !== undefined) {
      const existing = turn.items[existingIndex];
      if (normalizeItemTypeName(existing.type) !== "agentMessage" || hasMessageText(existing) || hasAsyncQuestions(existing)) continue;
    }
    const key = signature(item);
    if (!key) continue;
    const index = aliases.get(item.id) ?? (synthetic(item) ? native : replay).get(key)?.pop();
    if (index === undefined) continue;
    // A blank item/started row can already own the ID of the matching
    // item/completed. Keep the visible row's position and drop just that stub.
    if (existingIndex !== undefined) placeholders.add(existingIndex);
    if (synthetic(item)) {
      if (newRows === incoming) newRows = [...incoming];
      newRows[i] = { ...item, id: oldRows[index].id };
    } else {
      if (oldRows === turn.items) oldRows = [...turn.items];
      oldRows[index] = { ...oldRows[index], id: item.id, asyncMessageAlias: oldRows[index].id };
    }
  }
  if (placeholders.size) oldRows = oldRows.filter((_, index) => !placeholders.has(index));
  return { oldRows, newRows };
}

function upsertItem(turn: CodexTurn, item: CodexItem, completed = false) {
  const normalizedItem = normalizeItem(item);
  if (isAsyncAgentMessage(normalizedItem)) {
    const { oldRows, newRows } = alignAsyncMessageIds(turn, [normalizedItem]);
    turn.items = oldRows;
    normalizedItem.id = newRows[0].id;
  } else if (completed && normalizedItem.type === "agentMessage") {
    const incoming = [normalizedItem];
    turn.items = alignFinalMessageId(turn, incoming, finalAgentMessage(incoming, terminalHistoryStatuses.has(turn.status)));
  }
  const index = turn.items.length > 0 && turn.items[turn.items.length - 1].id === normalizedItem.id
    ? turn.items.length - 1
    : turn.items.findIndex((candidate) => candidate.id === normalizedItem.id);
  if (index === -1) {
    const contextCompactionIndex = isContextCompactionItem(normalizedItem) ? findContextCompactionItemIndex(turn.items) : -1;
    if (contextCompactionIndex !== -1) {
      const items = [...turn.items];
      items[contextCompactionIndex] = mergeItem(items[contextCompactionIndex], normalizedItem);
      turn.items = items;
      return;
    }
    turn.items = [...turn.items, normalizedItem];
    return;
  }
  const items = [...turn.items];
  items[index] = mergeItem(items[index], normalizedItem, turn);
  turn.items = items;
}

function resolveConversationRunningTurn(state: ConversationState) {
  if (state.activeTurnId && state.thread.turns.some((turn) => turn.id === state.activeTurnId && String(turn.status ?? "") === "inProgress")) {
    return state.activeTurnId;
  }

  const activeTurn = [...state.thread.turns].reverse().find((turn) => String(turn.status ?? "") === "inProgress");
  return activeTurn ? activeTurn.id : null;
}

function pruneLivePlansForRunningTurns(livePlans: ConversationState["livePlans"], turns: CodexTurn[]) {
  const runningTurnIds = new Set(turns.filter((turn) => String(turn.status ?? "") === "inProgress").map((turn) => turn.id));
  const pruned = Object.fromEntries(Object.entries(livePlans).filter(([turnId]) => runningTurnIds.has(turnId)));
  return Object.keys(pruned).length === Object.keys(livePlans).length ? livePlans : pruned;
}

function isLiveThreadStatus(status: string | null | undefined) {
  return status === "running" || status === "active";
}

function realtimeTurnIdForThread(threadId: string) {
  return `realtime:${threadId}`;
}

function isRealtimeTurnId(turnId: string | null | undefined) {
  return String(turnId ?? "").startsWith("realtime:");
}

function hasNonRealtimeTurnActivity(state: ConversationState) {
  return state.thread.turns.some((turn) => {
    if (isRealtimeTurnId(turn.id)) {
      return false;
    }
    if (String(turn.status ?? "") === "inProgress") {
      return true;
    }
    return turn.items.some((item) => normalizeItemTypeName(item.type) !== "userMessage");
  });
}

function withoutRealtimeTurn(state: ConversationState) {
  const lastTurn = state.thread.turns.at(-1);
  if (!isRealtimeTurnId(state.activeTurnId) && !isRealtimeTurnId(lastTurn?.id)) {
    return state;
  }
  const filteredTurns = state.thread.turns.filter((turn) => !isRealtimeTurnId(turn.id));
  if (filteredTurns.length === state.thread.turns.length && !isRealtimeTurnId(state.activeTurnId)) {
    return state;
  }
  return {
    ...state,
    activeTurnId: isRealtimeTurnId(state.activeTurnId) ? null : state.activeTurnId,
    thread: {
      ...state.thread,
      turns: filteredTurns
    }
  };
}

function realtimeItemTypeForRole(role: unknown) {
  const normalized = String(role ?? "").toLowerCase();
  return normalized === "user" || normalized === "human" ? "userMessage" : "agentMessage";
}

function preferProgressiveString(existing: unknown, incoming: unknown) {
  if (typeof incoming !== "string") {
    return typeof existing === "string" ? existing : incoming;
  }
  if (typeof existing !== "string") {
    return incoming;
  }
  if (!incoming) {
    return existing;
  }
  if (!existing) {
    return incoming;
  }
  if (incoming.includes(existing)) {
    return incoming;
  }
  if (existing.includes(incoming)) {
    return existing;
  }
  return incoming.length >= existing.length ? incoming : existing;
}

function mergeStringArray(existing: unknown, incoming: unknown) {
  const existingEntries = Array.isArray(existing) ? existing.map((entry) => String(entry)) : [];
  const incomingEntries = Array.isArray(incoming) ? incoming.map((entry) => String(entry)) : [];
  if (existingEntries.length === 0) {
    return incomingEntries;
  }
  if (incomingEntries.length === 0) {
    return existingEntries;
  }

  const merged: string[] = [];
  const size = Math.max(existingEntries.length, incomingEntries.length);
  for (let index = 0; index < size; index += 1) {
    merged[index] = preferProgressiveString(existingEntries[index], incomingEntries[index]) as string;
  }
  return merged;
}

function preferRicherArray<T>(existing: unknown, incoming: unknown): T[] | undefined {
  const existingEntries = Array.isArray(existing) ? (existing as T[]) : null;
  const incomingEntries = Array.isArray(incoming) ? (incoming as T[]) : null;
  if (!existingEntries?.length) {
    return incomingEntries ?? undefined;
  }
  if (!incomingEntries?.length) {
    return existingEntries;
  }
  return incomingEntries.length >= existingEntries.length ? incomingEntries : existingEntries;
}

function mergeStructuredMetadata(existing: unknown, incoming: unknown): unknown {
  if (incoming === undefined || incoming === null) {
    return existing;
  }
  if (existing === undefined || existing === null) {
    return incoming;
  }
  if (Array.isArray(existing) && Array.isArray(incoming)) {
    return incoming.length >= existing.length ? incoming : existing;
  }
  if (
    typeof existing === "object" &&
    typeof incoming === "object" &&
    !Array.isArray(existing) &&
    !Array.isArray(incoming)
  ) {
    const existingRecord = existing as Record<string, unknown>;
    const incomingRecord = incoming as Record<string, unknown>;
    const merged: Record<string, unknown> = { ...existingRecord };
    for (const [key, value] of Object.entries(incomingRecord)) {
      merged[key] = mergeStructuredMetadata(existingRecord[key], value);
    }
    return merged;
  }
  return incoming;
}

export function getCommandOutput(item: CodexItem): string {
  if (typeof item.aggregatedOutput === "string" && item.aggregatedOutput.length > 0) {
    return item.aggregatedOutput;
  }
  const result = item.result;
  if (typeof result === "string") return result;
  if (!result || typeof result !== "object") return "";
  const content = "content" in result ? result.content : result;
  if (typeof content === "string") return content;
  const parts = Array.isArray(content) ? content : [content];
  return parts.flatMap((part) => {
    if (typeof part === "string") return [part];
    if (!part || typeof part !== "object") return [];
    if (typeof part.text === "string") return [part.text];
    if (typeof part.output === "string") return [part.output];
    return [];
  }).join("\n");
}

function commandTextLength(command: unknown) {
  if (typeof command === "string") return command.trim().length;
  return Array.isArray(command) ? command.join(" ").trim().length : 0;
}

function isSettledReply(turn: CodexTurn, item: CodexItem) {
  // Test lifecycle metadata first to avoid scanning a growing live string on every delta.
  return item.type === "agentMessage" &&
    (item.lifecycleStatus === "completed" ||
      (!item.lifecycleStatus && isExplicitFinal(item) && !turn.completionInferred && terminalHistoryStatuses.has(turn.status))) &&
    hasMessageText(item);
}

function mergeItem(existingItem: CodexItem | undefined, incomingItem: CodexItem, turn?: CodexTurn): CodexItem {
  const normalizedIncomingItem = normalizeItem(incomingItem);
  if (!existingItem) {
    return normalizedIncomingItem;
  }
  const normalizedExistingItem = normalizeItem(existingItem);
  // A replay can have a complete answer without a native lifecycle marker.
  // Carry its status across ID reconciliation before merging a late prefix.
  if (turn && !normalizedExistingItem.lifecycleStatus && isSettledReply(turn, normalizedExistingItem)) {
    normalizedExistingItem.lifecycleStatus = "completed";
  }
  if (existingItem.completionLineage && !incomingItem.completionLineage && incomingItem.languageBridgeTranslated &&
      originalMessageText(existingItem) !== originalMessageText(incomingItem)) {
    return existingItem;
  }
  if (!normalizedIncomingItem.type || normalizedIncomingItem.type === "unknown") {
    normalizedIncomingItem.type = normalizedExistingItem.type;
  }

  const merged: CodexItem = {
    ...normalizedExistingItem,
    ...normalizedIncomingItem
  };
  if (isAsyncAgentMessage(normalizedExistingItem)) {
    merged.delivery = "async";
    if (!Array.isArray(merged.questions) || !merged.questions.length) merged.questions = normalizedExistingItem.questions;
  }
  if (merged.type === "agentMessage" && normalizedExistingItem.phase &&
      (!normalizedIncomingItem.phase || (isExplicitFinal(existingItem) && !isExplicitFinal(incomingItem)))) {
    merged.phase = normalizedExistingItem.phase;
  }
  if (normalizedExistingItem.type === "contextCompaction" && normalizedIncomingItem.type === "contextCompaction") {
    merged.id = normalizedExistingItem.id;
  }

  if (normalizedExistingItem.detailState === "loaded" && normalizedIncomingItem.detailState !== "loaded") {
    merged.detailState = "loaded";
  } else if (normalizedExistingItem.detailState === "inline" && normalizedIncomingItem.detailState === "deferred") {
    merged.detailState = "inline";
  }

  merged.detailPreview =
    typeof normalizedIncomingItem.detailPreview === "string" && normalizedIncomingItem.detailPreview.trim()
      ? normalizedIncomingItem.detailPreview
      : (normalizedExistingItem.detailPreview ?? null);
  merged.title =
    typeof normalizedIncomingItem.title === "string" && normalizedIncomingItem.title.trim()
      ? normalizedIncomingItem.title
      : (normalizedExistingItem.title ?? null);

  // A confirmed completion can correct or shorten the streamed answer. Text
  // length only measures progress while neither side has a completed reply.
  const confirmed = normalizedIncomingItem.completionLineage && hasMessageText(normalizedIncomingItem);
  if (normalizedIncomingItem.languageBridgeTranslated && hasMessageText(normalizedIncomingItem)) {
    merged.text = normalizedIncomingItem.text;
  } else if (existingItem.languageBridgeTranslated && (confirmed
    ? originalMessageText(existingItem) === originalMessageText(normalizedIncomingItem)
    : originalMessageText(existingItem).startsWith(originalMessageText(normalizedIncomingItem)))) {
    merged.text = existingItem.text;
  } else if (confirmed) {
    merged.text = normalizedIncomingItem.text;
    delete merged.originalText;
    delete merged.languageBridgeTranslated;
    delete merged.languageBridgeOutputLanguage;
  } else if (existingItem.completionLineage && hasMessageText(normalizedExistingItem)) {
    merged.text = normalizedExistingItem.text;
    merged.completionLineage = existingItem.completionLineage;
  } else if (merged.type === "agentMessage" && existingItem.lifecycleStatus === "inProgress" &&
      incomingItem.lifecycleStatus === "completed" && isExplicitFinal(normalizedIncomingItem) &&
      !existingItem.languageBridgeTranslated && hasMessageText(normalizedIncomingItem)) {
    // A native completion can correct a much longer draft before the
    // authoritative tail read arrives. Sparse snapshots still merge below.
    merged.text = normalizedIncomingItem.text;
  } else if (merged.type === "agentMessage" && normalizedExistingItem.lifecycleStatus === "completed" &&
      incomingItem.lifecycleStatus === "inProgress" && hasMessageText(normalizedExistingItem)) {
    merged.text = normalizedExistingItem.text;
  } else if ("text" in normalizedExistingItem || "text" in normalizedIncomingItem) {
    merged.text = preferProgressiveString(normalizedExistingItem.text, normalizedIncomingItem.text);
  }
  if ("aggregatedOutput" in existingItem || "aggregatedOutput" in incomingItem) {
    merged.aggregatedOutput = preferProgressiveString(existingItem.aggregatedOutput, incomingItem.aggregatedOutput);
  }
  if ("summary" in existingItem || "summary" in incomingItem) {
    merged.summary = mergeStringArray(existingItem.summary, incomingItem.summary);
  }
  if ("changes" in existingItem || "changes" in incomingItem) {
    merged.changes =
      existingItem.detailState === "loaded" && incomingItem.detailState === "deferred"
        ? existingItem.changes
        : preferRicherArray(existingItem.changes, incomingItem.changes);
  }
  if ("command" in existingItem || "command" in incomingItem) {
    merged.command =
      commandTextLength(existingItem.command) > commandTextLength(incomingItem.command)
        ? existingItem.command
        : (incomingItem.command ?? existingItem.command);
  }
  if ("diff" in existingItem || "diff" in incomingItem) {
    merged.diff = preferProgressiveString(existingItem.diff, incomingItem.diff);
  }
  if ("original" in existingItem || "original" in incomingItem) {
    merged.original = preferProgressiveString(existingItem.original, incomingItem.original);
  }
  if ("modified" in existingItem || "modified" in incomingItem) {
    merged.modified = preferProgressiveString(existingItem.modified, incomingItem.modified);
  }
  if ("query" in existingItem || "query" in incomingItem) {
    merged.query = preferProgressiveString(existingItem.query, incomingItem.query);
  }
  if ("prompt" in existingItem || "prompt" in incomingItem) {
    merged.prompt = preferProgressiveString(existingItem.prompt, incomingItem.prompt);
  }
  if (incomingItem.invocation !== undefined || existingItem.invocation !== undefined) {
    merged.invocation = incomingItem.invocation ?? existingItem.invocation;
  }
  if (incomingItem.result !== undefined || existingItem.result !== undefined) {
    merged.result = incomingItem.result ?? existingItem.result;
  }
  if (incomingItem.action !== undefined || existingItem.action !== undefined) {
    merged.action = incomingItem.action ?? existingItem.action;
  }
  if (incomingItem.tool !== undefined || existingItem.tool !== undefined) {
    merged.tool = incomingItem.tool ?? existingItem.tool;
  }
  if (incomingItem.lifecycleStatus !== undefined || normalizedExistingItem.lifecycleStatus !== undefined) {
    const incomingLifecycle = incomingItem.lifecycleStatus;
    const existingLifecycle = normalizedExistingItem.lifecycleStatus;
    merged.lifecycleStatus =
      existingLifecycle === "completed" && incomingLifecycle === "inProgress"
        ? existingLifecycle
        : (incomingLifecycle ?? existingLifecycle);
  }
  if (incomingItem.status !== undefined || existingItem.status !== undefined) {
    const incomingStatus = String(incomingItem.status ?? "");
    const existingStatus = String(existingItem.status ?? "");
    const existingIsTerminal = ["completed", "failed", "cancelled", "canceled", "aborted"].includes(existingStatus);
    const incomingIsRunning = ["running", "inProgress", "pending"].includes(incomingStatus);
    merged.status = existingIsTerminal && incomingIsRunning ? existingItem.status : (incomingItem.status ?? existingItem.status);
  }
  for (const key of [
    "annotations",
    "memoryCitation",
    "memory_citation",
    "internalChatMessageMetadataPassthrough",
    "internal_chat_message_metadata_passthrough",
    "metadata",
    "_meta"
  ]) {
    if (key in normalizedExistingItem || key in normalizedIncomingItem) {
      merged[key] = mergeStructuredMetadata(normalizedExistingItem[key], normalizedIncomingItem[key]);
    }
  }
  for (const key of ["content", "citations", "citationResults", "results", "sources"]) {
    if (key in normalizedExistingItem || key in normalizedIncomingItem) {
      merged[key] = preferRicherArray(normalizedExistingItem[key], normalizedIncomingItem[key]);
    }
  }

  return merged;
}

function mergeTurnStatus(existingStatus: string | null | undefined, incomingStatus: string | null | undefined) {
  const existing = String(existingStatus ?? "");
  const incoming = String(incomingStatus ?? "");
  if (!existing) {
    return incoming;
  }
  if (!incoming || existing === incoming) {
    return existing || incoming;
  }
  if (existing === "inProgress" && incoming !== "inProgress") {
    return incoming;
  }
  if (incoming === "inProgress" && existing !== "inProgress") {
    return existing;
  }
  return incoming;
}

function userMessageSignature(item: CodexItem) {
  const firstText = (...values: unknown[]) =>
    values.find((value): value is string => typeof value === "string" && Boolean(value.trim())) ?? "";
  const normalize = (text: string) => text.replace(/\s+/gu, " ").trim();
  const text = normalize(firstText(item.text, item.message, item.value));
  const content = Array.isArray(item.content)
    ? normalize(item.content.map(part => firstText(part?.text, part?.content, part?.value, part)).join("\n\n"))
    : "";
  // A rollout can repeat the entire content in text. Preserve repeated parts
  // within content and keep distinct top-level text in the comparison.
  return text && content && text !== content ? `${text} ${content}` : content || text;
}

// Partial snapshots can omit a question but contain its reply. Keep missing
// dialogue rows after the last user or question shared with the snapshot.
function restoreMissingDialogue(existing: CodexItem[], incoming: CodexItem[], incomingById: Map<string, CodexItem>) {
  const userIds = new Map<string, string>();
  for (const item of incoming) {
    if (normalizeItemTypeName(item.type) !== "userMessage") continue;
    const signature = userMessageSignature(item);
    if (signature) userIds.set(signature, item.id);
  }
  let anchor: string | undefined;
  const after = new Map<string | undefined, CodexItem[]>();
  for (const item of existing) {
    const user = normalizeItemTypeName(item.type) === "userMessage";
    if (!user && !isAsyncAgentMessage(item)) continue;
    const sharedId = incomingById.has(item.id) ? item.id : user ? userIds.get(userMessageSignature(item)) : undefined;
    if (sharedId !== undefined) {
      anchor = sharedId;
    } else {
      const group = after.get(anchor);
      if (group) group.push(item);
      else after.set(anchor, [item]);
    }
  }
  const rows = after.get(undefined) ?? [];
  for (const item of incoming) {
    rows.push(item);
    for (const retained of after.get(item.id) ?? []) rows.push(retained);
  }
  return rows;
}

function mergeTurnItems(existingItems: CodexItem[], incomingItems: CodexItem[], incomingFinal: CodexItem | null) {
  if (incomingItems.length === 0) return existingItems;
  const existingById = new Map(existingItems.map((item) => [item.id, item] as const));
  const incomingById = new Map(incomingItems.map((item) => [item.id, item] as const));
  const incomingSubsetOfExisting = incomingItems.every((item) => existingById.has(item.id));
  const keepExistingOrder = incomingSubsetOfExisting && existingItems.length >= incomingItems.length;
  let orderedBase = keepExistingOrder ? existingItems : incomingItems;
  if (!keepExistingOrder && existingItems.some(item => !incomingById.has(item.id) && isAsyncAgentMessage(item))) {
    orderedBase = restoreMissingDialogue(existingItems, incomingItems, incomingById);
  }
  const merged = orderedBase.map((baseItem) => {
    const incoming = incomingById.get(baseItem.id);
    return incoming ? mergeItem(existingById.get(baseItem.id), incoming) : baseItem;
  });
  const seenIds = new Set(merged.map((item) => item.id));

  // Rows retained from the previous view can include an older answer. Keep
  // them before the current snapshot's final response when combining orders.
  const finalIndex = incomingFinal && (!keepExistingOrder || incomingFinal.completionLineage)
    ? merged.findIndex((item) => item.id === incomingFinal.id)
    : -1;
  const tail = finalIndex >= 0 ? merged.splice(finalIndex, incomingFinal?.completionLineage ? 1 : merged.length) : [];
  for (const item of existingItems) {
    if (seenIds.has(item.id)) {
      continue;
    }
    merged.push(item);
    seenIds.add(item.id);
  }

  for (const item of tail) merged.push(item);

  const userMessageSignatures = new Set<string>();
  const deduped: CodexItem[] = [];
  for (const item of merged) {
    const itemType = normalizeItemTypeName(item.type);
    if (itemType === "contextCompaction") {
      const contextCompactionIndex = findContextCompactionItemIndex(deduped);
      if (contextCompactionIndex === -1) {
        deduped.push({ ...item, type: itemType });
      } else {
        deduped[contextCompactionIndex] = mergeItem(deduped[contextCompactionIndex], { ...item, type: itemType });
      }
      continue;
    }
    if (itemType !== "userMessage") {
      // The tail confirms exactly one reply. A later expansion may reorder
      // older answers, so they must no longer carry completion authority.
      if (incomingFinal?.completionLineage && item.completionLineage && item.id !== incomingFinal.id) {
        const older = { ...item };
        delete older.completionLineage;
        deduped.push(older);
      } else {
        deduped.push(item);
      }
      continue;
    }

    const signature = userMessageSignature(item);
    if (signature && userMessageSignatures.has(signature)) {
      continue;
    }
    if (signature) {
      userMessageSignatures.add(signature);
    }
    deduped.push(item);
  }

  return deduped;
}

function mergeTurn(existingTurn: CodexTurn | undefined, incomingTurn: CodexTurn): CodexTurn {
  if (existingTurn === incomingTurn) return existingTurn;
  if (!existingTurn) {
    return cloneTurn(incomingTurn);
  }

  const keepTerminalStatus = incomingTurn.completionInferred && !existingTurn.completionInferred &&
    terminalHistoryStatuses.has(existingTurn.status);
  const status = keepTerminalStatus ? existingTurn.status : mergeTurnStatus(existingTurn.status, incomingTurn.status);
  const completedAt = status === "inProgress" ? null : (incomingTurn.completedAt ?? existingTurn.completedAt);
  const durationMs = status === "inProgress" ? null : (incomingTurn.durationMs ?? existingTurn.durationMs);

  const final = finalAgentMessage(incomingTurn.items, terminalHistoryStatuses.has(incomingTurn.status));
  const { oldRows, newRows } = alignAsyncMessageIds(existingTurn, incomingTurn.items);
  const aligned = oldRows === existingTurn.items ? existingTurn : { ...existingTurn, items: oldRows };
  const items = mergeTurnItems(alignFinalMessageId(aligned, newRows, final), newRows, final);
  let detailState = incomingTurn.detailState ?? existingTurn.detailState;
  let hiddenItemCount = incomingTurn.hiddenItemCount ?? existingTurn.hiddenItemCount ?? 0;
  if (existingTurn.detailState === "full" && incomingTurn.detailState !== "full") {
    // A later collapsed snapshot can cover work the user has already opened.
    const knownWorkCount = getTurnHistoryItems({ ...incomingTurn, items, status }).collapsedItems.length;
    if (knownWorkCount >= hiddenItemCount) {
      detailState = "full";
      hiddenItemCount = 0;
    }
  }

  return {
    ...existingTurn,
    ...incomingTurn,
    items,
    status,
    completionInferred: !keepTerminalStatus && terminalHistoryStatuses.has(incomingTurn.status)
      ? incomingTurn.completionInferred
      : existingTurn.completionInferred,
    error: incomingTurn.error ?? existingTurn.error,
    startedAt: incomingTurn.startedAt ?? existingTurn.startedAt,
    completedAt,
    durationMs,
    detailState,
    hiddenItemCount
  };
}

export function mergeConversationTurnState(existingTurn: CodexTurn, incomingTurn: CodexTurn): CodexTurn {
  return mergeTurn(existingTurn, incomingTurn);
}

function normalizeTurnTimestamp(value: number | null | undefined) {
  if (typeof value !== "number" || !Number.isFinite(value) || value <= 0) {
    return null;
  }
  return value < 10_000_000_000 ? value * 1000 : value;
}

function uuidV7Timestamp(id: string | null | undefined) {
  const compact = String(id ?? "").replace(/-/g, "");
  if (!/^[0-9a-f]{12}7/iu.test(compact)) {
    return null;
  }

  const value = Number.parseInt(compact.slice(0, 12), 16);
  return Number.isSafeInteger(value) && value > 0 ? value : null;
}

function turnChronologyValue(turn: CodexTurn) {
  return (
    normalizeTurnTimestamp(turn.startedAt) ??
    uuidV7Timestamp(turn.id) ??
    normalizeTurnTimestamp(turn.completedAt)
  );
}

function normalizeTurnOrder(turns: CodexTurn[]) {
  let previous = -Infinity;
  for (const turn of turns) {
    const order = turnChronologyValue(turn) ?? Infinity;
    if (order < previous) return sortTurns(turns);
    previous = order;
  }
  return turns;
}

function sortTurns(turns: CodexTurn[]) {
  return turns
    .map((turn, index) => ({
      turn,
      index,
      order: turnChronologyValue(turn)
    }))
    .sort((left, right) => {
      if (left.order !== null && right.order !== null && left.order !== right.order) {
        return left.order - right.order;
      }
      if (left.order !== null && right.order === null) {
        return -1;
      }
      if (left.order === null && right.order !== null) {
        return 1;
      }
      return left.index - right.index;
    })
    .map((entry) => entry.turn);
}

function mergeTurns(
  existingTurns: CodexTurn[],
  incomingTurns: CodexTurn[],
  retainExistingOnly = true,
  activeTurnId: string | null = null
) {
  if (!retainExistingOnly) {
    const existingById = new Map(existingTurns.map((turn) => [turn.id, turn] as const));
    // The runtime can name the active turn before its first row reaches the
    // rollout. Keep just that turn when replacing a window or rolling back.
    let missingActive = activeTurnId ? existingById.get(activeTurnId) : undefined;
    const merged = incomingTurns.map((turn) => {
      if (turn.id === activeTurnId) missingActive = undefined;
      return mergeTurn(existingById.get(turn.id), turn);
    });
    if (missingActive) merged.push(missingActive);
    return normalizeTurnOrder(merged);
  }
  // Turn objects also key the render cache. Only replace rows present in
  // this notification or hydration chunk.
  const incomingById = new Map(incomingTurns.map((turn) => [turn.id, turn] as const));
  const merged = existingTurns.map((turn) => {
    const incomingTurn = incomingById.get(turn.id);
    if (!incomingTurn) return turn;
    incomingById.delete(turn.id);
    return mergeTurn(turn, incomingTurn);
  });
  for (const turn of incomingById.values()) merged.push(cloneTurn(turn));

  return normalizeTurnOrder(merged);
}

function mergePendingRequests(
  existingRequests: SessionDetailPayload["pendingRequests"],
  incomingRequests: SessionDetailPayload["pendingRequests"]
) {
  const existingById = new Map(existingRequests.map((request) => [request.id, request] as const));
  const merged = new Map<string, (typeof incomingRequests)[number]>();
  for (const request of incomingRequests) {
    merged.set(request.id, {
      ...existingById.get(request.id),
      ...request
    });
  }
  return [...merged.values()].sort((left, right) => String(left.createdAt ?? "").localeCompare(String(right.createdAt ?? "")));
}

function mergeQueue(existingQueue: SessionDetailPayload["queue"], incomingQueue: SessionDetailPayload["queue"]) {
  const existingItemCount = Array.isArray(existingQueue.items) ? existingQueue.items.length : 0;
  const incomingItemCount = Array.isArray(incomingQueue.items) ? incomingQueue.items.length : 0;
  if (incomingItemCount === 0 && existingItemCount > 0 && !incomingQueue.resumeRequired) {
    return incomingQueue;
  }

  const existingUpdatedAt = Number(existingQueue.updatedAt ?? 0);
  const incomingUpdatedAt = Number(incomingQueue.updatedAt ?? 0);
  return existingUpdatedAt > incomingUpdatedAt ? existingQueue : incomingQueue;
}

function mergeHydration(
  existingHydration: SessionDetailPayload["hydration"],
  incomingHydration: SessionDetailPayload["hydration"],
  loadedTurns: number
) {
  const totalTurns =
    typeof incomingHydration.totalTurns === "number"
      ? Math.max(incomingHydration.totalTurns, loadedTurns)
      : typeof existingHydration.totalTurns === "number"
        ? Math.max(existingHydration.totalTurns, loadedTurns)
        : null;

  return {
    state: incomingHydration.state,
    loadedTurns: Math.max(incomingHydration.loadedTurns, loadedTurns),
    totalTurns,
    remainingTurns:
      typeof totalTurns === "number"
        ? Math.max(totalTurns - Math.max(incomingHydration.loadedTurns, loadedTurns), 0)
        : incomingHydration.remainingTurns,
    message: incomingHydration.message,
    recovery: incomingHydration.recovery
  } satisfies SessionDetailPayload["hydration"];
}

export function createConversationState(detail: SessionDetailPayload): ConversationState {
  return {
    ...detail,
    thread: {
      ...detail.thread,
      turns: normalizeTurnOrder(detail.thread.turns.map(cloneTurn))
    },
    livePlans: {},
    liveDiffs: {}
  };
}

export function mergeConversationState(
  current: ConversationState,
  detail: SessionDetailPayload,
  retainCurrentOnlyTurns = true
): ConversationState {
  const incomingSettled = !isLiveThreadStatus(detail.thread.status) && !detail.activeTurnId;
  const mergedTurns = mergeTurns(current.thread.turns, detail.thread.turns, retainCurrentOnlyTurns, detail.activeTurnId).map((turn) =>
    incomingSettled && turn.status === "inProgress" &&
    (!retainCurrentOnlyTurns || detail.thread.turns.some((candidate) => candidate.id === turn.id))
      ? {
          ...turn,
          status: detail.thread.status === "failed" || detail.thread.status === "error" ? "failed" : "completed",
          completionInferred: true,
          completedAt: turn.completedAt ?? Date.now()
        }
      : turn
  );
  const hasLiveTurn = mergedTurns.some((turn) => String(turn.status ?? "") === "inProgress");
  const staleIncomingLiveStatus = !hasLiveTurn && isLiveThreadStatus(detail.thread.status);
  const threadStatus = hasLiveTurn
    ? (isLiveThreadStatus(detail.thread.status) ? detail.thread.status : current.thread.status || "running")
    : staleIncomingLiveStatus
      ? current.thread.status
      : detail.thread.status;
  const activeTurnId = hasLiveTurn
    ? (detail.activeTurnId && mergedTurns.some((turn) => turn.id === detail.activeTurnId && turn.status === "inProgress")
        ? detail.activeTurnId
        : (mergedTurns.find((turn) => turn.status === "inProgress")?.id ?? null))
    : null;
  const livePlans = pruneLivePlansForRunningTurns(current.livePlans, mergedTurns);
  const staleMetadata = current.thread.updatedAt > detail.thread.updatedAt;

  return {
    ...detail,
    activeTurnId,
    thread: {
      ...current.thread,
      ...detail.thread,
      isSubagent: current.thread.isSubagent || detail.thread.isSubagent,
      name: staleMetadata && !detail.thread.name?.trim() ? current.thread.name : detail.thread.name,
      preview: staleMetadata && !detail.thread.preview?.trim() ? current.thread.preview : detail.thread.preview,
      turns: mergedTurns,
      status: threadStatus,
      updatedAt: Math.max(Number(current.thread.updatedAt ?? 0), Number(detail.thread.updatedAt ?? 0))
    },
    queue: mergeQueue(current.queue, detail.queue),
    pendingRequests: mergePendingRequests(current.pendingRequests, detail.pendingRequests),
    goal: detail.goal ?? current.goal ?? null,
    tokenUsage: detail.tokenUsage ?? current.tokenUsage ?? null,
    hydration: mergeHydration(current.hydration, detail.hydration, mergedTurns.length),
    livePlans,
    liveDiffs: current.liveDiffs
  };
}

export function applyStreamEvent(current: ConversationState, event: StreamEvent): ConversationState {
  const next: ConversationState = {
    ...current,
    thread: { ...current.thread }
  };

  if (event.kind === "serverRequest") {
    if (!next.pendingRequests.some((request) => request.id === event.id)) {
      next.pendingRequests = [...current.pendingRequests, {
        id: event.id,
        method: event.method,
        params: event.params,
        createdAt: new Date().toISOString()
      }];
    }
    return next;
  }

  const { method, params } = event;

  if (method === "serverRequest/resolved") {
    const requestId = String(params.requestId ?? params.request_id ?? "");
    next.pendingRequests = next.pendingRequests.filter((request) => request.id !== requestId);
    return next;
  }

  if (method === "thread/name/updated") {
    next.thread.name =
      (params.threadName as string | null | undefined) ??
      (params.thread_name as string | null | undefined) ??
      (params.name as string | null | undefined) ??
      null;
    return next;
  }

  if (method === "thread/status/changed") {
    const incomingStatus = typeof params.status === "string" ? params.status : next.thread.status;
    next.thread.status = incomingStatus;
    if (!isLiveThreadStatus(incomingStatus)) {
      const completedAt = Date.now();
      const settledTurnStatus = incomingStatus === "failed" || incomingStatus === "error" ? "failed" : "completed";
      next.thread.turns = next.thread.turns.map((turn) =>
        String(turn.status ?? "") === "inProgress"
          ? {
              ...turn,
              status: settledTurnStatus,
              completionInferred: true,
              completedAt: turn.completedAt ?? completedAt
            }
          : turn
      );
      next.activeTurnId = null;
      next.livePlans = pruneLivePlansForRunningTurns(next.livePlans, next.thread.turns);
    }
    return next;
  }

  if (method === "codex-webui/preferencesUpdated") {
    next.preferences = params.preferences as SessionDetailPayload["preferences"];
    return next;
  }

  if (method === "codex-webui/skillsUpdated") {
    next.selectedSkills = Array.isArray(params.selectedSkills) ? (params.selectedSkills as SessionDetailPayload["selectedSkills"]) : [];
    return next;
  }

  if (method === "codex-webui/attachmentsUpdated") {
    next.attachments = Array.isArray(params.attachments) ? (params.attachments as SessionDetailPayload["attachments"]) : [];
    return next;
  }

  if (method === "codex-webui/queueUpdated") {
    next.queue = mergeQueue(next.queue, (params.queue as SessionDetailPayload["queue"]) ?? next.queue);
    return next;
  }

  if (method === "codex-webui/languageBridgeResponseTranslated") {
    const turnId = String(params.turnId ?? "");
    const itemId = String(params.itemId ?? "");
    const translatedText = String(params.text ?? "");
    if (!turnId || !itemId || !translatedText) {
      return next;
    }
    const seeded = ensureTurn(next, turnId);
    const final = finalAgentMessage(seeded.turn.items, true);
    const matchingFinal = final && originalMessageText(final) === String(params.originalText ?? "").trim();
    if (final?.completionLineage && params.originalText && !matchingFinal) return current;
    const existing = seeded.turn.items.find((candidate) => candidate.id === itemId) ??
      (matchingFinal ? final : null) ??
      { id: itemId, type: "agentMessage", text: "" };
    upsertItem(seeded.turn, {
      ...existing,
      type: existing.type || "agentMessage",
      phase: "final_answer",
      originalText: existing.originalText ?? params.originalText ?? existing.text ?? "",
      text: translatedText,
      languageBridgeTranslated: true,
      languageBridgeOutputLanguage: params.language ?? null
    }, true);
    next.thread.turns = seeded.turns;
    return next;
  }

  if (method === "thread/tokenUsage/updated") {
    next.tokenUsage = (params.tokenUsage as SessionDetailPayload["tokenUsage"]) ?? null;
    return next;
  }

  if (method === "thread/goal/updated") {
    next.goal = (params.goal as SessionDetailPayload["goal"]) ?? null;
    return next;
  }

  if (method === "thread/goal/cleared") {
    next.goal = null;
    return next;
  }

  if (method === "codex-webui/sessionHydrationStarted") {
    next.hydration = {
      state: "loading",
      loadedTurns: Number(params.loadedTurns ?? 0),
      totalTurns: typeof params.totalTurns === "number" ? Number(params.totalTurns) : null,
      remainingTurns: typeof params.remainingTurns === "number" ? Number(params.remainingTurns) : next.hydration.remainingTurns,
      message: null,
      recovery: {
        available: false,
        issue: null,
        totalLines: null,
        recoverableLines: null,
        skippedLines: null
      }
    };
    return next;
  }

  if (method === "codex-webui/sessionHydrationChunk") {
    const incomingTurns = Array.isArray(params.turns) ? (params.turns as CodexTurn[]) : [];
    next.thread.turns = mergeTurns(next.thread.turns, incomingTurns.filter((turn) => turn?.id));
    next.hydration = {
      state: "loading",
      loadedTurns: Number(params.loadedTurns ?? next.thread.turns.length),
      totalTurns: typeof params.totalTurns === "number" ? Number(params.totalTurns) : next.hydration.totalTurns,
      remainingTurns: typeof params.remainingTurns === "number" ? Number(params.remainingTurns) : next.hydration.remainingTurns,
      message: null,
      recovery: {
        available: false,
        issue: null,
        totalLines: null,
        recoverableLines: null,
        skippedLines: null
      }
    };
    return next;
  }

  if (method === "codex-webui/sessionHydrationCompleted") {
    next.hydration = {
      state: "complete",
      loadedTurns: Number(params.loadedTurns ?? next.thread.turns.length),
      totalTurns: typeof params.totalTurns === "number" ? Number(params.totalTurns) : next.thread.turns.length,
      remainingTurns: typeof params.remainingTurns === "number" ? Number(params.remainingTurns) : 0,
      message: null,
      recovery: {
        available: false,
        issue: null,
        totalLines: null,
        recoverableLines: null,
        skippedLines: null
      }
    };
    if (typeof params.activeTurnId === "string" || params.activeTurnId === null) {
      next.activeTurnId = (params.activeTurnId as string | null) ?? null;
    }
    if (next.thread.status !== "running" && next.thread.status !== "active") {
      next.activeTurnId = resolveConversationRunningTurn(next);
    }
    next.livePlans = pruneLivePlansForRunningTurns(next.livePlans, next.thread.turns);
    return next;
  }

  if (method === "codex-webui/sessionHydrationFailed") {
    next.hydration = {
      state: "error",
      loadedTurns: next.hydration.loadedTurns,
      totalTurns: next.hydration.totalTurns,
      remainingTurns: next.hydration.remainingTurns,
      message: typeof params.message === "string" ? params.message : "Failed to load session history.",
      recovery:
        params.recovery && typeof params.recovery === "object"
          ? {
              available: Boolean((params.recovery as Record<string, unknown>).available),
              issue:
                typeof (params.recovery as Record<string, unknown>).issue === "string"
                  ? String((params.recovery as Record<string, unknown>).issue)
                  : null,
              totalLines:
                typeof (params.recovery as Record<string, unknown>).totalLines === "number"
                  ? Number((params.recovery as Record<string, unknown>).totalLines)
                  : null,
              recoverableLines:
                typeof (params.recovery as Record<string, unknown>).recoverableLines === "number"
                  ? Number((params.recovery as Record<string, unknown>).recoverableLines)
                  : null,
              skippedLines:
                typeof (params.recovery as Record<string, unknown>).skippedLines === "number"
                  ? Number((params.recovery as Record<string, unknown>).skippedLines)
                  : null
            }
          : next.hydration.recovery
    };
    return next;
  }

  if (method === "turn/plan/updated") {
    const turnId = String(params.turnId ?? "");
    next.livePlans = { ...current.livePlans };
    next.livePlans[turnId] = {
      explanation: (params.explanation as string | null | undefined) ?? null,
      plan: Array.isArray(params.plan) ? (params.plan as Array<{ step: string; status: string }>) : []
    };
    return next;
  }

  if (method === "turn/diff/updated") {
    const turnId = String(params.turnId ?? "");
    next.liveDiffs = { ...current.liveDiffs, [turnId]: String(params.diff ?? "") };
    return next;
  }

  if (method === "thread/realtime/started") {
    if (hasNonRealtimeTurnActivity(next)) {
      return next;
    }
    const turnId = realtimeTurnIdForThread(next.thread.id);
    const seeded = ensureTurn(next, turnId, {
      status: "inProgress",
      startedAt: Date.now(),
      completedAt: null,
      durationMs: null
    });
    next.thread.turns = seeded.turns;
    next.activeTurnId = turnId;
    next.thread.status = "running";
    return next;
  }

  if (method === "thread/realtime/transcript/delta" || method === "thread/realtime/transcript/done") {
    if (hasNonRealtimeTurnActivity(next)) {
      return withoutRealtimeTurn(next);
    }
    const turnId = realtimeTurnIdForThread(next.thread.id);
    const role = String(params.role ?? "assistant");
    const itemId = `${turnId}:${role}`;
    const seeded = ensureTurn(next, turnId, {
      status: "inProgress",
      startedAt: Date.now(),
      completedAt: null,
      durationMs: null
    });
    const existing =
      seeded.turn.items.find((candidate) => candidate.id === itemId) ??
      ({
        id: itemId,
        type: realtimeItemTypeForRole(role),
        text: ""
      } satisfies CodexItem);
    const nextText =
      method === "thread/realtime/transcript/done"
        ? String(params.text ?? existing.text ?? "")
        : `${String(existing.text ?? "")}${String(params.delta ?? "")}`;

    upsertItem(seeded.turn, {
      ...existing,
      type: realtimeItemTypeForRole(role),
      text: nextText
    });
    next.thread.turns = seeded.turns;
    next.activeTurnId = turnId;
    next.thread.status = "running";
    return next;
  }

  if (method === "thread/realtime/error") {
    if (hasNonRealtimeTurnActivity(next)) {
      return withoutRealtimeTurn(next);
    }
    const turnId = realtimeTurnIdForThread(next.thread.id);
    const seeded = ensureTurn(next, turnId, {
      status: "inProgress",
      startedAt: Date.now(),
      completedAt: null,
      durationMs: null
    });
    upsertItem(seeded.turn, {
      id: `${turnId}:error`,
      type: "agentMessage",
      text: `Realtime error: ${String(params.message ?? params.error ?? "Unknown error")}`
    });
    next.thread.turns = seeded.turns;
    next.activeTurnId = turnId;
    next.thread.status = "running";
    return next;
  }

  if (method === "thread/realtime/closed") {
    const turnId = realtimeTurnIdForThread(next.thread.id);
    const seeded = ensureTurn(next, turnId, {
      status: "completed"
    });
    seeded.turn.status = "completed";
    seeded.turn.completedAt = seeded.turn.completedAt ?? Date.now();
    next.thread.turns = seeded.turns;
    if (next.activeTurnId === turnId) {
      next.activeTurnId = null;
    }
    if (!resolveConversationRunningTurn(next)) {
      next.thread.status = "completed";
    }
    return next;
  }

  if (method === "turn/started" || method === "turn/completed") {
    const incoming = params.turn as Partial<CodexTurn> | undefined;
    const id = String(incoming?.id ?? params.turnId ?? "").trim();
    if (!id) return current;
    const turn: CodexTurn = {
      error: null, startedAt: null, completedAt: null, durationMs: null,
      ...incoming,
      id,
      items: Array.isArray(incoming?.items) ? incoming.items : [],
      status: method === "turn/completed" && !terminalHistoryStatuses.has(incoming?.status ?? "")
        ? "completed" : incoming?.status || "inProgress"
    };
    if (method === "turn/completed") {
      // Reconnects can skip item/completed and deliver only the terminal turn.
      turn.items = turn.items.map((item) =>
        normalizeItemTypeName(item.type) === "agentMessage" && isExplicitFinal(item)
          ? { ...item, lifecycleStatus: "completed" }
          : item
      );
    }
    const withoutRealtime = withoutRealtimeTurn(next);
    next.thread.turns = withoutRealtime.thread.turns;
    next.activeTurnId = withoutRealtime.activeTurnId;
    next.thread.turns = mergeTurns(next.thread.turns, [turn]);
    if (method === "turn/started" && next.thread.turns.some((entry) =>
      entry.id === turn.id && terminalHistoryStatuses.has(entry.status)
    )) return next;
    next.activeTurnId = method === "turn/started" ? turn.id : next.activeTurnId === turn.id ? null : next.activeTurnId;
    if (method === "turn/completed" && next.livePlans[turn.id]) {
      next.livePlans = { ...current.livePlans };
      delete next.livePlans[turn.id];
    }
    if (method === "turn/started") {
      next.thread.status = "running";
    }
    if (next.thread.status !== "running" && next.thread.status !== "active") {
      next.activeTurnId = resolveConversationRunningTurn(next);
    }
    if (method === "turn/completed" && !next.activeTurnId && (next.thread.status === "running" || next.thread.status === "active")) {
      next.thread.status = "completed";
    }
    return next;
  }

  if (method === "item/started" || method === "item/completed") {
    const turnId = String(params.turnId ?? "");
    if (!turnId) {
      return next;
    }
    const withoutRealtime = withoutRealtimeTurn(next);
    next.thread.turns = withoutRealtime.thread.turns;
    next.activeTurnId = withoutRealtime.activeTurnId;
    const seeded = ensureTurn(next, turnId, {
      status: isLiveThreadStatus(next.thread.status) ? "inProgress" : "completed"
    });
    const streamItem = params.item as Partial<CodexItem> | undefined;
    const id = String(streamItem?.id ?? params.itemId ?? "").trim();
    if (!id) return current;
    const itemType = normalizeItemTypeName(streamItem?.type ?? "unknown");
    if (itemType === "unknown" && !seeded.turn.items.some((item) => item.id === id)) return current;
    const lifecycleStatus = itemType === "contextCompaction" || itemType === "agentMessage"
      ? (method === "item/started" ? "inProgress" : "completed")
      : streamItem?.lifecycleStatus;
    upsertItem(seeded.turn, {
      ...streamItem,
      id,
      type: itemType,
      lifecycleStatus
    }, method === "item/completed");
    next.thread.turns = seeded.turns;
    if (isLiveThreadStatus(next.thread.status) && seeded.turn.status === "inProgress" && !next.activeTurnId) {
      next.activeTurnId = turnId;
    }
    return next;
  }

  if (
    method === "item/agentMessage/delta" ||
    method === "item/plan/delta" ||
    method === "item/reasoning/textDelta" ||
    method === "item/reasoning/summaryTextDelta" ||
    method === "item/reasoning/summaryPartAdded" ||
    method === "item/commandExecution/outputDelta"
  ) {
    const turnId = String(params.turnId ?? "");
    const itemId = String(params.itemId ?? "");
    if (!turnId || !itemId) return current;
    const withoutRealtime = withoutRealtimeTurn(next);
    next.activeTurnId = withoutRealtime.activeTurnId;
    const { turn, turns } = ensureTurn(withoutRealtime, turnId, {
      status: isLiveThreadStatus(next.thread.status) ? "inProgress" : "completed"
    });

    // A delta appends to one field. Merging it as a full snapshot would scan
    // the growing text and reconcile the same metadata on every token.
    const index = turn.items.findLastIndex((item) => item.id === itemId);
    const existing = turn.items[index];
    if (method === "item/agentMessage/delta" &&
        (existing?.completionLineage || existing?.languageBridgeTranslated ||
         (existing && isSettledReply(turn, existing)))) {
      return current;
    }
    const delta = String(params.delta ?? "");
    let item: CodexItem;
    if (method === "item/commandExecution/outputDelta") {
      item = {
        ...(existing ?? { id: itemId, type: "commandExecution", command: "", cwd: next.preferences.cwd }),
        aggregatedOutput: String(existing?.aggregatedOutput ?? "") + delta
      };
    } else if (method === "item/reasoning/summaryTextDelta" || method === "item/reasoning/summaryPartAdded") {
      const summary = Array.isArray(existing?.summary) ? [...existing.summary] : [];
      const summaryIndex = Number(params.summaryIndex ?? 0);
      summary[summaryIndex] = String(summary[summaryIndex] ?? "") + (method === "item/reasoning/summaryTextDelta" ? delta : "");
      item = { ...(existing ?? { id: itemId, type: "reasoning", text: "" }), summary };
    } else {
      const type = method === "item/agentMessage/delta" ? "agentMessage" : method === "item/plan/delta" ? "plan" : "reasoning";
      item = {
        ...(existing ?? { id: itemId, type }),
        text: String(existing?.text ?? "") + delta
      };
      if (!existing && type === "agentMessage") item.lifecycleStatus = "inProgress";
    }
    const items = turn.items.slice();
    items[index < 0 ? items.length : index] = item;
    turn.items = items;
    next.thread.turns = turns;
    if (isLiveThreadStatus(next.thread.status) && turn.status === "inProgress" && !next.activeTurnId) {
      next.activeTurnId = turnId;
    }
    return next;
  }

  return next;
}
