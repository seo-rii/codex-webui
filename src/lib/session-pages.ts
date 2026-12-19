import type { SessionListPatchPayload, SessionSummary } from "./types";

type SessionLineage = Partial<Pick<SessionSummary, "isSubagent" | "agentNickname" | "agentRole">> & {
  parentThreadId?: string | null;
  parent_thread_id?: string | null;
  attachedToThreadId?: string | null;
  attached_to_thread_id?: string | null;
  ephemeral?: boolean;
  source?: unknown;
};

export function isSubagentSessionSummary(session: SessionLineage | null | undefined) {
  if (!session) return false;
  const { source } = session;
  return Boolean(
    session.isSubagent === true ||
    session.agentNickname?.trim() ||
    session.agentRole?.trim() ||
    session.parentThreadId?.trim() ||
    session.parent_thread_id?.trim() ||
    (source && typeof source === "object" && "subAgent" in source && source.subAgent) ||
    (source && typeof source === "object" && "subagent" in source && source.subagent) ||
    (typeof source === "string" && /^subAgent(?:Review|Compact|ThreadSpawn|Other|_.*)?$/i.test(source))
  );
}

// Attached threads have an owner independent of fork or subagent lineage.
export function isHiddenSessionSummary(session: SessionLineage | null | undefined) {
  const source = session?.source;
  return isSubagentSessionSummary(session) || session?.ephemeral === true || Boolean(
    session?.attachedToThreadId?.trim() || session?.attached_to_thread_id?.trim() ||
    (source && typeof source === "object" && "internal" in source && source.internal) ||
    (typeof source === "string" && /^(?:exec|internal_.*|memory_consolidation)$/i.test(source))
  );
}

export function isPlaceholderThreadTitle(value: string | null | undefined, defaultTitle: string) {
  const name = value?.trim();
  return !name || name === "New thread" || name === defaultTitle;
}

export function inferDisplayThreadTitle(text: string) {
  let source = text.replace(/\s+/g, " ").trim();
  if (!source) return null;

  // Ignore leading slash commands and skill names if a prompt follows them.
  source = source.replace(/^(?:[$/][A-Za-z0-9_-]+ )+/u, "");
  const candidate = source.split(/(?<=[.?!])\s+|\s[-:|]\s/u, 1)[0]
    .replace(/^[#>*`\-.\d()\[\]\s]+/u, "")
    .replace(
      /(해줘|해주세요|해 줘|고쳐줘|고쳐 줘|수정해줘|수정해 줘|추가해줘|추가해 줘|구현해줘|구현해 줘|만들어줘|만들어 줘|계속 작업해|계속 진행해|계속해|부탁해|please|can you|could you|help me)\s*$/iu,
      ""
    )
    .replace(/[.?!…。]+$/u, "")
    .trim() || source;
  return candidate.length > 60 ? `${candidate.slice(0, 60).trimEnd()}...` : candidate;
}

export function getDisplayThreadTitle(
  name: string | null | undefined,
  preview: string | null | undefined | (() => string | null | undefined),
  defaultTitle: string
) {
  const explicitTitle = isPlaceholderThreadTitle(name, defaultTitle) ? null : name?.trim() ?? null;
  // A literal "New session" may be user-entered. Only substitute a useful preview for display.
  if (explicitTitle && !/^new session$/i.test(explicitTitle)) return explicitTitle;
  const text = typeof preview === "function" ? preview() : preview;
  return inferDisplayThreadTitle(text ?? "") ?? explicitTitle;
}

export function findSelectedSessionSummary(
  sessions: readonly SessionSummary[],
  selectedId: string | null,
  selectedProfileId: string | null
) {
  if (!selectedId) return null;
  let unprofiled: SessionSummary | null = null;
  for (const session of sessions) {
    if (session.id !== selectedId) continue;
    if (!selectedProfileId || session.profileId === selectedProfileId) return session;
    if (!session.profileId) unprofiled ??= session;
  }
  return unprofiled;
}

// The sidebar's direct children are vertically ordered rows followed by pagination controls.
// A keyed row retains its DOM node when it moves, even if another profile has the same ID.
export function captureSessionListScroll(list: HTMLElement) {
  if (list.scrollTop <= 0) return null;
  const children = list.children;
  const top = list.getBoundingClientRect().top;
  let low = 0;
  let high = children.length;
  let offset = 0;
  while (low < high) {
    const mid = Math.floor((low + high) / 2);
    const rowOffset = children[mid].getBoundingClientRect().top - top;
    if (rowOffset < -4) {
      low = mid + 1;
    } else {
      high = mid;
      offset = rowOffset;
    }
  }
  const row = children[low];
  if (!row?.hasAttribute("data-session-id")) return null;
  return () => {
    if (row.parentElement !== list) return;
    const delta = row.getBoundingClientRect().top - list.getBoundingClientRect().top - offset;
    if (delta) list.scrollTop += delta;
  };
}

// Preserve the first occurrence and the original references across page boundaries.
export function mergePageByKey<T>(first: T[], second: T[], key: (item: T) => string) {
  const result: T[] = [];
  const seen = new Set<string>();
  for (const page of [first, second]) {
    for (const item of page) {
      const id = key(item);
      if (seen.has(id)) continue;
      seen.add(id);
      result.push(item);
    }
  }
  return result;
}

export function rememberPageProfiles(
  known: Record<string, string>,
  summaries: Pick<SessionSummary, "id" | "profileId">[]
) {
  let next = known;
  for (const { id, profileId } of summaries) {
    if (!id || !profileId || next[id] === profileId) continue;
    if (next === known) next = { ...known };
    next[id] = profileId;
  }
  return next;
}

// Patch ordering and version hints are keyed by raw session ID. Reject
// ambiguous patches so the caller can fetch a complete, profile-aware page.
export function resolveSessionListPatch(
  sessions: SessionSummary[],
  patch: SessionListPatchPayload["patch"],
  isHidden: (session: SessionSummary) => boolean
) {
  const byId = new Map<string, SessionSummary>();
  for (const session of sessions) {
    if (byId.has(session.id)) return null;
    byId.set(session.id, session);
  }
  const seen = new Set<string>();
  for (const session of patch.upserts) {
    if (seen.has(session.id)) return null;
    seen.add(session.id);
    if (isHidden(session)) byId.delete(session.id);
    else byId.set(session.id, session);
  }
  seen.clear();
  const ordered: SessionSummary[] = [];
  for (const id of patch.sessionIds) {
    const session = byId.get(id);
    if (seen.has(id) || !session || isHidden(session)) return null;
    seen.add(id);
    ordered.push(session);
  }
  return ordered;
}
