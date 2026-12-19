import type { SessionListPatchPayload, SessionSummary } from "./types";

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
    if (!isHidden(session)) byId.set(session.id, session);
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
