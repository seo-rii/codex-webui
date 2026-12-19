export type SessionCachePersistMode = "interactive" | "stream" | "terminal";

export const SESSION_CACHE_INTERACTIVE_DELAY_MS = 120;
export const SESSION_CACHE_STREAM_IDLE_DELAY_MS = 2_500;

export function sessionCachePersistDelay(mode: SessionCachePersistMode) {
  return mode === "stream" ? SESSION_CACHE_STREAM_IDLE_DELAY_MS : SESSION_CACHE_INTERACTIVE_DELAY_MS;
}

export function sessionCacheModeForStreamEvent(event: { kind: string; method?: string }): SessionCachePersistMode {
  if (event.kind !== "notification") {
    return "stream";
  }
  if (
    event.method === "turn/completed" ||
    event.method === "thread/realtime/closed" ||
    event.method === "thread/status/changed" ||
    event.method === "codex-webui/queueUpdated" ||
    event.method === "error"
  ) {
    return "terminal";
  }
  return "stream";
}

// Deltas extend a single idle deadline. A pending user edit or terminal
// update still gets its short delay, even while a new stream is active.
export class SessionCacheTimer {
  private timer: ReturnType<typeof setTimeout> | null = null;
  private idleUntil: number | null = null;

  cancel() {
    if (this.timer !== null) clearTimeout(this.timer);
    this.timer = null;
    this.idleUntil = null;
  }

  schedule(mode: SessionCachePersistMode, persist: () => void) {
    const delay = sessionCachePersistDelay(mode);
    if (mode === "stream") {
      if (this.timer !== null && this.idleUntil === null) return;
      this.idleUntil = Date.now() + delay;
      if (this.timer !== null) return;
    } else {
      this.cancel();
    }
    const flush = () => {
      const remaining = this.idleUntil === null ? 0 : this.idleUntil - Date.now();
      if (remaining > 0) {
        this.timer = setTimeout(flush, Math.min(delay, remaining));
        return;
      }
      this.timer = null;
      this.idleUntil = null;
      persist();
    };
    this.timer = setTimeout(flush, delay);
  }
}
