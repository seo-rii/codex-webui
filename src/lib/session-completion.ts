import type { SessionDetailPayload, SessionLatestCompletedTurnPayload } from "./types";

export function isEmptyIdleHistory(detail: SessionDetailPayload) {
  return detail.thread.status === "idle" && !detail.activeTurnId &&
    detail.thread.turns.length === 0 && detail.hydration.state === "complete" &&
    detail.hydration.totalTurns === 0 && !detail.pendingRequests.length;
}

// A metadata update can advance the session timestamp without creating a
// turn. Only an already verified, unchanged baseline can end that probe.
// A named target, a still-growing rollout, or an unknown version must retry.
export function isUnchangedCompletionProbe(
  payload: SessionLatestCompletedTurnPayload,
  expectedTurnId: string | null,
  afterTurnId: string | null,
  verifiedVersion: string | null
) {
  return !expectedTurnId && Boolean(afterTurnId && verifiedVersion) &&
    payload.turnId === afterTurnId && payload.completionVersion === verifiedVersion &&
    payload.sourceStable && payload.settled && !payload.expectedTurnReady &&
    (payload.threadStatus === "completed" || payload.threadStatus === "idle");
}
