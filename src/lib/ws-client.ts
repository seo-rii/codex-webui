import { base } from "$app/paths";

import type { GlobalStreamEvent, StreamEvent, TerminalEvent, WsConnectionState } from "$lib/types";

type ClientEnvelope =
  | {
      kind: "request";
      id: string;
      method: string;
      params: unknown;
    }
  | {
      kind: "ping";
      nonce?: string;
    };

type ServerEnvelope =
  | {
      kind: "ready";
      connectionId: string;
    }
  | {
      kind: "response";
      id: string;
      ok: boolean;
      result?: unknown;
      error?: string;
    }
  | {
      kind: "event";
      sessionId: string;
      profileId?: string | null;
      event: StreamEvent;
    }
  | {
      kind: "terminalEvent";
      terminalId: string;
      event: TerminalEvent;
    }
  | {
      kind: "globalEvent";
      event: GlobalStreamEvent;
    }
  | {
      kind: "resyncRequired";
      reason: string;
    }
  | {
      kind: "pong";
      nonce?: string;
    };

type PendingRequest = {
  message: Extract<ClientEnvelope, { kind: "request" }>;
  resolve: (value: unknown) => void;
  reject: (error: Error) => void;
  replayable: boolean;
  sentGeneration: number | null;
  timeoutTimer: ReturnType<typeof setTimeout>;
  snapshotKey: string | null;
  retirementTimer?: ReturnType<typeof setTimeout>;
};

type SessionEventHandler = (event: StreamEvent) => void;
type TerminalEventHandler = (event: TerminalEvent) => void;
type SessionSubscriptionOptions = {
  includeInitialQueue?: boolean;
  profileId?: string | null;
};
type SessionSubscriptionState = {
  sessionId: string;
  options: Required<SessionSubscriptionOptions>;
  desired: boolean;
  syncedGeneration: number | null;
  syncing: boolean;
  retryAttempt: number;
  retryTimer: ReturnType<typeof setTimeout> | null;
};
type AuxiliarySubscriptionState = {
  kind: "global" | "terminal";
  terminalId: string | null;
  desired: boolean;
  syncedGeneration: number | null;
  syncing: boolean;
  retryAttempt: number;
  retryTimer: ReturnType<typeof setTimeout> | null;
  retryExhaustedGeneration: number | null;
};

const HEARTBEAT_MS = 20_000;
const CONNECT_TIMEOUT_MS = 12_000;
const PONG_TIMEOUT_MS = 10_000;
const FOREGROUND_STALE_MS = HEARTBEAT_MS + PONG_TIMEOUT_MS;
const REQUEST_TIMEOUT_MS = 720_000;
const SUBSCRIPTION_REQUEST_TIMEOUT_MS = 15_000;
const RECONNECT_DELAYS = [250, 500, 1000, 2000, 4000];
const SUBSCRIPTION_RETRY_DELAYS = [500, 1000, 2000, 5000, 10_000, 30_000];
const GLOBAL_SUBSCRIPTION_KEY = "global";
const ACKNOWLEDGED_SUBSCRIPTION_METHODS = new Set([
  "events/subscribe",
  "events/unsubscribe",
  "session/subscribe",
  "session/unsubscribe",
  "terminal/subscribe",
  "terminal/unsubscribe"
]);
const MAX_INFLIGHT_REQUESTS = 20;
const MAX_INFLIGHT_READ_REQUESTS = 12;
// Opening a session starts one transcript and one draft read together.
const MAX_UNWATCHED_SNAPSHOT_READS = MAX_INFLIGHT_READ_REQUESTS - 2;
const ABANDONED_SNAPSHOT_GRACE_MS = 15_000;
const WS_GZIP_FRAME_MAGIC = new Uint8Array([0x43, 0x57, 0x5a, 0x31]);
const DEDUPED_READ_METHODS = new Set([
  "arena/list",
  "audit/list",
  "catalog/get",
  "codex/apps/list",
  "codex/features/list",
  "codex/hooks/list",
  "codex/mcp/status/list",
  "codex/plugins/list",
  "codex/plugins/read",
  "codex/realtime/listVoices",
  "codex/skills/list",
  "config/get",
  "diagnostics/parser/compare",
  "directories/browse",
  "editor/file/get",
  "files/search",
  "git/commit/diff",
  "git/file/get",
  "git/file/resolve",
  "git/github/pull",
  "git/github/pulls",
  "git/repositories/list",
  "git/status",
  "git/worktrees/list",
  "memory/status",
  "notifications/list",
  "runtime/checkUpdate",
  "runtime/processes/list",
  "runtime/quota",
  "runtime/status",
  "session/get",
  "session/goal/get",
  "session/itemDetail/get",
  "session/latestCompletedTurn/get",
  "session/olderTurns/get",
  "session/queue/get",
  "session/rollbackTargets/list",
  "session/search",
  "session/turn/get",
  "sessions/list",
  "sessions/search",
  "terminal/list",
  "terminal/read"
]);

function appPath(pathname: string) {
  const normalized = pathname.startsWith("/") ? pathname : `/${pathname}`;
  return `${base}${normalized}` || "/";
}

function nextDelay(attempt: number) {
  return RECONNECT_DELAYS[Math.min(attempt, RECONNECT_DELAYS.length - 1)];
}

function makeRequestId() {
  if (typeof crypto !== "undefined" && typeof crypto.randomUUID === "function") {
    return crypto.randomUUID();
  }

  return `ws-${Date.now()}-${Math.random().toString(36).slice(2, 10)}`;
}

function normalizeJsonForKey(value: unknown): unknown {
  if (value === null || typeof value === "string" || typeof value === "number" || typeof value === "boolean") {
    return value;
  }
  if (Array.isArray(value)) {
    return value.map((item) => (typeof item === "undefined" ? null : normalizeJsonForKey(item)));
  }
  if (typeof value === "object") {
    const input = value as Record<string, unknown>;
    const output: Record<string, unknown> = {};
    for (const key of Object.keys(input).sort()) {
      const item = input[key];
      if (typeof item === "undefined" || typeof item === "function" || typeof item === "symbol") {
        continue;
      }
      output[key] = normalizeJsonForKey(item);
    }
    return output;
  }
  return null;
}

function dedupeKeyForRequest(method: string, params: unknown) {
  if (!DEDUPED_READ_METHODS.has(method)) {
    return null;
  }
  try {
    return `${method}:${JSON.stringify(normalizeJsonForKey(params))}`;
  } catch {
    return null;
  }
}

function requestCanReplayAfterReconnect(method: string, params: unknown) {
  if (method === "sessions/list" || method === "session/get") return true;
  if (!params || typeof params !== "object") {
    return false;
  }
  const payload = params as Record<string, unknown>;
  if (method === "turn/send" || method === "turn/steer") {
    return typeof payload.clientUserMessageId === "string" && payload.clientUserMessageId.trim().length > 0;
  }
  if (method === "session/queue/enqueue") {
    return typeof payload.clientRequestId === "string" && payload.clientRequestId.trim().length > 0;
  }
  return false;
}

function normalizeSubscriptionProfileId(profileId: string | null | undefined) {
  const value = typeof profileId === "string" ? profileId.trim() : "";
  return value || "default";
}

function sessionSubscriptionKey(sessionId: string, profileId: string | null | undefined) {
  return `${normalizeSubscriptionProfileId(profileId)}:${sessionId}`;
}

function snapshotKeyForRequest(method: string, params: unknown) {
  if (method !== "session/get" && method !== "session/draft/get" && method !== "session/latestCompletedTurn/get") {
    return null;
  }
  if (!params || typeof params !== "object") return null;
  const { sessionId, profileId, requestProfileId } = params as Record<string, unknown>;
  if (typeof sessionId !== "string") return null;
  const profile = typeof profileId === "string" && profileId.trim() ? profileId : requestProfileId;
  return sessionSubscriptionKey(sessionId, typeof profile === "string" ? profile : null);
}

function isReadRequest(request: PendingRequest) {
  // Draft reads use the same slots but must not deduplicate across a draft write.
  return request.snapshotKey !== null || DEDUPED_READ_METHODS.has(request.message.method);
}

function terminalSubscriptionKey(terminalId: string) {
  return `terminal:${terminalId}`;
}

function profileIdFromSessionEvent(event: StreamEvent) {
  const params = event && typeof event === "object" && "params" in event ? event.params : null;
  if (!params || typeof params !== "object") {
    return null;
  }
  const profileId = (params as { profileId?: unknown; profile_id?: unknown }).profileId ?? (params as { profile_id?: unknown }).profile_id;
  return typeof profileId === "string" && profileId.trim() ? profileId.trim() : null;
}

export class WebSocketRpcClient {
  private socket: WebSocket | null = null;
  private compressionEnabled = true;
  private reconnectTimer: ReturnType<typeof setTimeout> | null = null;
  private heartbeatTimer: ReturnType<typeof setInterval> | null = null;
  private connectTimeoutTimer: ReturnType<typeof setTimeout> | null = null;
  private pongTimeoutTimer: ReturnType<typeof setTimeout> | null = null;
  private reconnectAttempt = 0;
  private connectionGeneration = 0;
  private restoringSubscriptions = false;
  private manualClose = false;
  private hasConnectedOnce = false;
  private lastActivityAt = 0;
  private pending = new Map<string, PendingRequest>();
  private inflightReadRequests = new Map<string, Promise<unknown>>();
  private sessionHandlers = new Map<string, Set<SessionEventHandler>>();
  private sessionSubscriptionOptions = new Map<string, Required<SessionSubscriptionOptions>>();
  private sessionSubscriptionStates = new Map<string, SessionSubscriptionState>();
  private auxiliarySubscriptionStates = new Map<string, AuxiliarySubscriptionState>();
  private terminalHandlers = new Map<string, Set<TerminalEventHandler>>();
  private globalHandlers = new Set<(event: GlobalStreamEvent) => void>();
  private reconnectListeners = new Set<() => void>();
  private resyncRequiredListeners = new Set<(reason: string) => void>();
  private connectionState: WsConnectionState = "idle";
  private connectionStateListeners = new Set<(state: WsConnectionState) => void>();
  private defaultProfileId: string | null = null;
  private sessionReadGeneration = 0;
  private incomingMessageChain: Promise<void> = Promise.resolve();

  setDefaultProfileId(profileId: string | null | undefined) {
    const normalized = typeof profileId === "string" && profileId.trim() ? profileId.trim() : null;
    this.defaultProfileId = normalized;
  }

  request<T>(method: string, params: unknown = {}, timeoutMs = REQUEST_TIMEOUT_MS): Promise<T> {
    if (typeof window === "undefined") {
      return Promise.reject(new Error("WebSocket requests are only available in the browser."));
    }

    const scopedParams =
      this.defaultProfileId && params && typeof params === "object" && !Array.isArray(params) && !("requestProfileId" in params)
        ? { ...(params as Record<string, unknown>), requestProfileId: this.defaultProfileId }
        : params;
    let dedupeKey = dedupeKeyForRequest(method, scopedParams);
    if (dedupeKey && (method === "session/get" || method === "session/latestCompletedTurn/get")) {
      dedupeKey += ":" + this.sessionReadGeneration;
    }
    if (dedupeKey) {
      const existing = this.inflightReadRequests.get(dedupeKey);
      if (existing) {
        return existing as Promise<T>;
      }
    }

    const id = makeRequestId();
    const message: Extract<ClientEnvelope, { kind: "request" }> = {
      kind: "request",
      id,
      method,
      params: scopedParams
    };

    const promise = new Promise<T>((resolve, reject) => {
      const timeoutTimer = setTimeout(() => {
        const pending = this.pending.get(id);
        if (!pending) {
          return;
        }

        this.pending.delete(id);
        clearTimeout(pending.retirementTimer);
        pending.reject(new Error("WebSocket request timed out."));
        this.sendPing(true);
        this.flushPending();
      }, timeoutMs);

      this.pending.set(id, {
        message,
        resolve: resolve as (value: unknown) => void,
        reject,
        replayable: requestCanReplayAfterReconnect(method, scopedParams),
        sentGeneration: null,
        snapshotKey: snapshotKeyForRequest(method, scopedParams),
        timeoutTimer
      });
      this.ensureConnected();
      this.flushPending();
    });
    if (dedupeKey) {
      this.inflightReadRequests.set(dedupeKey, promise);
      const cleanup = () => {
        if (this.inflightReadRequests.get(dedupeKey) === promise) {
          this.inflightReadRequests.delete(dedupeKey);
        }
      };
      void promise.then(cleanup, cleanup);
    }
    return promise;
  }

  private discardSnapshot(pending: PendingRequest) {
    this.pending.delete(pending.message.id);
    clearTimeout(pending.timeoutTimer);
    clearTimeout(pending.retirementTimer);
    pending.reject(new DOMException("Session selection changed.", "AbortError"));
  }

  subscribeSession(sessionId: string, handler: SessionEventHandler, options: SessionSubscriptionOptions = {}) {
    const subscriptionKey = sessionSubscriptionKey(sessionId, options.profileId ?? null);
    const current = this.sessionHandlers.get(subscriptionKey) ?? new Set<SessionEventHandler>();
    const shouldSubscribe = current.size === 0;
    current.add(handler);
    this.sessionHandlers.set(subscriptionKey, current);
    if (shouldSubscribe) {
      const normalizedOptions = {
        includeInitialQueue: options.includeInitialQueue ?? true,
        profileId: normalizeSubscriptionProfileId(options.profileId ?? null)
      };
      this.sessionSubscriptionOptions.set(subscriptionKey, normalizedOptions);
      const state = this.sessionSubscriptionStates.get(subscriptionKey) ?? {
        sessionId,
        options: normalizedOptions,
        desired: true,
        syncedGeneration: null,
        syncing: false,
        retryAttempt: 0,
        retryTimer: null
      };
      this.clearSessionSubscriptionRetry(state);
      state.options = normalizedOptions;
      state.desired = true;
      this.sessionSubscriptionStates.set(subscriptionKey, state);
    }
    this.ensureConnected();
    if (shouldSubscribe) {
      void this.syncSessionSubscription(subscriptionKey);
    }

    return () => {
      const handlers = this.sessionHandlers.get(subscriptionKey);
      if (!handlers) {
        return;
      }

      handlers.delete(handler);
      if (handlers.size > 0) {
        return;
      }

      // A quick A → B → A switch needs a fresh snapshot. The old request
      // missed events while the session had no listener.
      this.sessionReadGeneration++;
      const options = this.sessionSubscriptionOptions.get(subscriptionKey);
      this.sessionHandlers.delete(subscriptionKey);
      // Never send obsolete queued snapshots. Sent reads keep their slots
      // until a reply or a bounded grace period, even after a quick switch back.
      for (const pending of this.pending.values()) {
        if (pending.snapshotKey !== subscriptionKey || pending.retirementTimer) continue;
        if (pending.sentGeneration === null) {
          this.discardSnapshot(pending);
        } else {
          pending.retirementTimer = setTimeout(() => {
            this.discardSnapshot(pending);
            this.flushPending();
          }, ABANDONED_SNAPSHOT_GRACE_MS);
        }
      }
      const state = this.sessionSubscriptionStates.get(subscriptionKey) ?? {
        sessionId,
        options: options ?? {
          includeInitialQueue: true,
          profileId: normalizeSubscriptionProfileId(null)
        },
        desired: false,
        syncedGeneration: null,
        syncing: false,
        retryAttempt: 0,
        retryTimer: null
      };
      this.clearSessionSubscriptionRetry(state);
      state.desired = false;
      this.sessionSubscriptionStates.set(subscriptionKey, state);
      void this.syncSessionSubscription(subscriptionKey);
    };
  }

  subscribeGlobal(handler: (event: GlobalStreamEvent) => void) {
    const shouldSubscribe = this.globalHandlers.size === 0;
    this.globalHandlers.add(handler);
    if (shouldSubscribe) {
      const state = this.auxiliarySubscriptionStates.get(GLOBAL_SUBSCRIPTION_KEY) ?? {
        kind: "global",
        terminalId: null,
        desired: true,
        syncedGeneration: null,
        syncing: false,
        retryAttempt: 0,
        retryTimer: null,
        retryExhaustedGeneration: null
      };
      this.clearAuxiliarySubscriptionRetry(state);
      state.desired = true;
      this.auxiliarySubscriptionStates.set(GLOBAL_SUBSCRIPTION_KEY, state);
    }
    this.ensureConnected();
    if (shouldSubscribe) {
      void this.syncAuxiliarySubscription(GLOBAL_SUBSCRIPTION_KEY);
    }

    return () => {
      this.globalHandlers.delete(handler);
      if (this.globalHandlers.size === 0) {
        const state = this.auxiliarySubscriptionStates.get(GLOBAL_SUBSCRIPTION_KEY);
        if (!state) {
          return;
        }
        this.clearAuxiliarySubscriptionRetry(state);
        state.desired = false;
        void this.syncAuxiliarySubscription(GLOBAL_SUBSCRIPTION_KEY);
      }
    };
  }

  subscribeTerminal(terminalId: string, handler: TerminalEventHandler) {
    const current = this.terminalHandlers.get(terminalId) ?? new Set<TerminalEventHandler>();
    const shouldSubscribe = current.size === 0;
    current.add(handler);
    this.terminalHandlers.set(terminalId, current);
    if (shouldSubscribe) {
      const subscriptionKey = terminalSubscriptionKey(terminalId);
      const state = this.auxiliarySubscriptionStates.get(subscriptionKey) ?? {
        kind: "terminal",
        terminalId,
        desired: true,
        syncedGeneration: null,
        syncing: false,
        retryAttempt: 0,
        retryTimer: null,
        retryExhaustedGeneration: null
      };
      this.clearAuxiliarySubscriptionRetry(state);
      state.desired = true;
      this.auxiliarySubscriptionStates.set(subscriptionKey, state);
    }
    this.ensureConnected();
    if (shouldSubscribe) {
      void this.syncAuxiliarySubscription(terminalSubscriptionKey(terminalId));
    }

    return () => {
      const handlers = this.terminalHandlers.get(terminalId);
      if (!handlers) {
        return;
      }

      handlers.delete(handler);
      if (handlers.size > 0) {
        return;
      }

      this.terminalHandlers.delete(terminalId);
      const subscriptionKey = terminalSubscriptionKey(terminalId);
      const state = this.auxiliarySubscriptionStates.get(subscriptionKey);
      if (!state) {
        return;
      }
      this.clearAuxiliarySubscriptionRetry(state);
      state.desired = false;
      void this.syncAuxiliarySubscription(subscriptionKey);
    };
  }

  onReconnect(listener: () => void) {
    this.reconnectListeners.add(listener);
    return () => {
      this.reconnectListeners.delete(listener);
    };
  }

  onResyncRequired(listener: (reason: string) => void) {
    this.resyncRequiredListeners.add(listener);
    return () => {
      this.resyncRequiredListeners.delete(listener);
    };
  }

  onConnectionState(listener: (state: WsConnectionState) => void) {
    this.connectionStateListeners.add(listener);
    listener(this.connectionState);
    return () => {
      this.connectionStateListeners.delete(listener);
    };
  }

  reconnectNow() {
    if (typeof window === "undefined" || !this.hasConnectionDemand()) {
      return;
    }

    if (this.reconnectTimer) {
      clearTimeout(this.reconnectTimer);
      this.reconnectTimer = null;
    }
    this.reconnectAttempt = 0;

    if (this.socket?.readyState === WebSocket.OPEN) {
      const staleOpenSocket = this.lastActivityAt > 0 && Date.now() - this.lastActivityAt > FOREGROUND_STALE_MS;
      if (staleOpenSocket) {
        this.forceReconnect();
        return;
      }
      this.retryExhaustedAuxiliarySubscriptions();
      this.sendPing(true);
      this.flushPending();
      return;
    }

    if (this.socket?.readyState === WebSocket.CONNECTING) {
      this.forceReconnect();
      return;
    }

    this.socket = null;
    this.manualClose = false;
    this.ensureConnected();
  }

  disconnect(message = "WebSocket connection closed.") {
    this.manualClose = true;
    if (this.reconnectTimer) {
      clearTimeout(this.reconnectTimer);
      this.reconnectTimer = null;
    }
    if (this.heartbeatTimer) {
      clearInterval(this.heartbeatTimer);
      this.heartbeatTimer = null;
    }
    this.clearConnectTimeout();
    this.clearPongTimeout();

    if (this.socket) {
      this.socket.close();
      this.socket = null;
    }
    this.setConnectionState("disconnected");

    for (const pending of this.pending.values()) {
      clearTimeout(pending.timeoutTimer);
      clearTimeout(pending.retirementTimer);
      pending.reject(new Error(message));
    }
    this.pending.clear();
    this.inflightReadRequests.clear();
    this.invalidateSubscriptionAcks();
  }

  private ensureConnected() {
    if (typeof window === "undefined") {
      return;
    }

    if (this.socket && (this.socket.readyState === WebSocket.OPEN || this.socket.readyState === WebSocket.CONNECTING)) {
      return;
    }

    this.manualClose = false;
    this.setConnectionState(this.hasConnectedOnce ? "reconnecting" : "connecting");
    this.incomingMessageChain = Promise.resolve();
    const socket = new WebSocket(this.buildWebSocketUrl());
    socket.binaryType = "arraybuffer";
    this.socket = socket;
    this.startConnectTimeout(socket);

    socket.addEventListener("open", () => {
      if (this.socket !== socket) {
        return;
      }

      this.clearConnectTimeout();
      this.clearPongTimeout();
      this.lastActivityAt = Date.now();
      const isReconnect = this.hasConnectedOnce;
      this.hasConnectedOnce = true;
      this.reconnectAttempt = 0;
      this.connectionGeneration += 1;
      this.startHeartbeat();
      // Enqueue every subscription before replayed requests can fill the socket.
      this.restoringSubscriptions = true;
      try {
        this.restoreSubscriptions();
      } finally {
        this.restoringSubscriptions = false;
      }
      this.flushPending();
      this.setConnectionState("connected");

      if (isReconnect) {
        for (const listener of this.reconnectListeners) {
          listener();
        }
      }
    });

    socket.addEventListener("message", (event) => {
      if (this.socket !== socket) {
        return;
      }
      this.lastActivityAt = Date.now();
      this.clearPongTimeout();
      this.incomingMessageChain = this.incomingMessageChain
        .then(async () => {
          if (this.socket !== socket) {
            return;
          }
          let text: string;
          if (typeof event.data === "string") {
            text = event.data;
          } else {
            const frame =
              event.data instanceof ArrayBuffer
                ? new Uint8Array(event.data)
                : new Uint8Array(await (event.data as Blob).arrayBuffer());
            const hasGzipMagic =
              frame.length > WS_GZIP_FRAME_MAGIC.length &&
              WS_GZIP_FRAME_MAGIC.every((byte, index) => frame[index] === byte);
            if (!hasGzipMagic || typeof DecompressionStream !== "function") {
              throw new Error("Unsupported compressed WebSocket frame.");
            }
            const compressed = frame.subarray(WS_GZIP_FRAME_MAGIC.length);
            const decompressed = new ReadableStream<BufferSource>({
              start(controller) {
                controller.enqueue(compressed);
                controller.close();
              }
            }).pipeThrough(new DecompressionStream("gzip"));
            const reader = decompressed.getReader();
            const chunks: Uint8Array[] = [];
            let totalLength = 0;
            while (true) {
              const { value, done } = await reader.read();
              if (done) {
                break;
              }
              chunks.push(value);
              totalLength += value.byteLength;
            }
            const decoded = new Uint8Array(totalLength);
            let offset = 0;
            for (const chunk of chunks) {
              decoded.set(chunk, offset);
              offset += chunk.byteLength;
            }
            text = new TextDecoder().decode(decoded);
          }
          if (this.socket === socket) {
            this.handleServerEnvelope(socket, text);
          }
        })
        .catch(() => {
          if (this.socket !== socket) {
            return;
          }
          if (typeof event.data !== "string") this.compressionEnabled = false;
          for (const listener of this.resyncRequiredListeners) {
            listener("compressedMessageDecodeFailed");
          }
          this.forceReconnect();
        });
    });

    socket.addEventListener("close", () => {
      if (this.socket !== socket) {
        return;
      }
      this.socket = null;
      this.stopHeartbeat();
      this.clearConnectTimeout();
      this.clearPongTimeout();
      this.invalidateSubscriptionAcks();

      if (!this.manualClose && this.hasConnectionDemand()) {
        this.setConnectionState("reconnecting");
        this.scheduleReconnect();
      } else {
        this.setConnectionState("disconnected");
      }
    });

    socket.addEventListener("error", () => {
      socket.close();
    });
  }

  private handleServerEnvelope(socket: WebSocket, text: string) {
    if (this.socket !== socket) {
      return;
    }
    let payload: ServerEnvelope;
    try {
      payload = JSON.parse(text) as ServerEnvelope;
    } catch {
      return;
    }

    if (payload.kind === "pong") {
      return;
    }

    if (payload.kind === "resyncRequired") {
      for (const listener of this.resyncRequiredListeners) {
        listener(payload.reason);
      }
      this.forceReconnect();
      return;
    }

    if (payload.kind === "response") {
      const pending = this.pending.get(payload.id);
      if (!pending) {
        return;
      }

      this.pending.delete(payload.id);
      clearTimeout(pending.timeoutTimer);
      clearTimeout(pending.retirementTimer);
      if (payload.ok) {
        pending.resolve(payload.result);
      } else {
        pending.reject(new Error(payload.error || "WebSocket request failed."));
      }
      this.flushPending();
      return;
    }

    if (payload.kind === "event") {
      const eventProfileId =
        normalizeSubscriptionProfileId(payload.profileId) !== "default" || payload.profileId
          ? normalizeSubscriptionProfileId(payload.profileId)
          : profileIdFromSessionEvent(payload.event);
      const handlerSets = eventProfileId
        ? [this.sessionHandlers.get(sessionSubscriptionKey(payload.sessionId, eventProfileId))]
        : Array.from(this.sessionHandlers.entries())
            .filter(([key]) => key.endsWith(`:${payload.sessionId}`))
            .map(([, handlers]) => handlers);
      if (handlerSets.every((handlers) => !handlers)) {
        return;
      }
      if (payload.event.kind === "notification" && payload.event.method === "codex-webui/sessionReconnected") {
        // Only the upstream listener changed. Refresh missed events while
        // keeping this socket and other sessions' pending requests intact.
        for (const listener of this.resyncRequiredListeners) listener("sessionReconnected");
        return;
      }
      for (const handlers of handlerSets) {
        if (!handlers) {
          continue;
        }
        for (const handler of handlers) {
          handler(payload.event);
        }
      }
      return;
    }

    if (payload.kind === "terminalEvent") {
      const handlers = this.terminalHandlers.get(payload.terminalId);
      if (!handlers) {
        return;
      }
      for (const handler of handlers) {
        handler(payload.event);
      }
      return;
    }

    if (payload.kind === "globalEvent") {
      for (const handler of this.globalHandlers) {
        handler(payload.event);
      }
    }
  }

  private scheduleReconnect() {
    if (this.reconnectTimer || !this.hasConnectionDemand()) {
      return;
    }

    const delay = nextDelay(this.reconnectAttempt);
    this.reconnectAttempt += 1;
    this.reconnectTimer = setTimeout(() => {
      this.reconnectTimer = null;
      this.ensureConnected();
    }, delay);
  }

  private hasConnectionDemand() {
    return this.pending.size > 0 || this.sessionHandlers.size > 0 || this.terminalHandlers.size > 0 || this.globalHandlers.size > 0;
  }

  private flushPending() {
    if (this.restoringSubscriptions || !this.socket || this.socket.readyState !== WebSocket.OPEN) {
      return;
    }

    for (const [id, pending] of [...this.pending.entries()]) {
      if (pending.sentGeneration === this.connectionGeneration) {
        continue;
      }
      if (pending.retirementTimer) {
        this.discardSnapshot(pending);
        continue;
      }
      if (pending.sentGeneration !== null && !pending.replayable) {
        this.pending.delete(id);
        clearTimeout(pending.timeoutTimer);
        const skippedReadReplay = isReadRequest(pending);
        pending.reject(
          new Error(
            skippedReadReplay
              ? "WebSocket reconnected before the read completed. Refreshing server state."
              : "WebSocket reconnected before the mutation completed. Refreshing server state."
          )
        );
        for (const listener of this.resyncRequiredListeners) {
          listener(skippedReadReplay ? "readReplaySkipped" : "mutationReplaySkipped");
        }
      }
    }

    let inflightRequests = 0;
    let inflightReadRequests = 0;
    const subscriptions: PendingRequest[] = [];
    const queuedRequests: PendingRequest[] = [];
    const deferredReads: PendingRequest[] = [];
    for (const pending of this.pending.values()) {
      if (pending.sentGeneration === this.connectionGeneration) {
        inflightRequests += 1;
        if (isReadRequest(pending)) inflightReadRequests += 1;
      } else if (ACKNOWLEDGED_SUBSCRIPTION_METHODS.has(pending.message.method)) {
        subscriptions.push(pending);
      } else if (!isReadRequest(pending)) {
        // Promote watched snapshots only within consecutive reads. A draft
        // read must never jump ahead of a queued save while connecting.
        for (const read of deferredReads) queuedRequests.push(read);
        deferredReads.length = 0;
        queuedRequests.push(pending);
      } else if (pending.snapshotKey && this.sessionHandlers.has(pending.snapshotKey)) {
        queuedRequests.push(pending);
      } else {
        deferredReads.push(pending);
      }
    }

    for (const pending of subscriptions.concat(queuedRequests, deferredReads)) {
      const read = isReadRequest(pending);
      if (inflightRequests >= MAX_INFLIGHT_REQUESTS) {
        break;
      }
      if (read && inflightReadRequests >= MAX_INFLIGHT_READ_REQUESTS) {
        continue;
      }
      if (
        pending.snapshotKey &&
        !this.sessionHandlers.has(pending.snapshotKey) &&
        inflightReadRequests >= MAX_UNWATCHED_SNAPSHOT_READS
      ) {
        continue;
      }

      try {
        this.socket.send(JSON.stringify(pending.message));
        pending.sentGeneration = this.connectionGeneration;
        inflightRequests += 1;
        if (read) {
          inflightReadRequests += 1;
        }
      } catch {
        this.socket.close();
        return;
      }
    }
  }

  private restoreSubscriptions() {
    // A subscription belongs to one socket, including changes still queued
    // when that socket closed. Rebuild from current listeners, not old ACKs.
    for (const [id, pending] of this.pending) {
      if (!ACKNOWLEDGED_SUBSCRIPTION_METHODS.has(pending.message.method)) continue;
      this.pending.delete(id);
      clearTimeout(pending.timeoutTimer);
      pending.reject(new Error("WebSocket subscription superseded by reconnect."));
    }

    for (const [subscriptionKey, state] of this.sessionSubscriptionStates.entries()) {
      this.clearSessionSubscriptionRetry(state);
      if (state.desired) {
        // The old sync loop checks object identity after awaiting its ACK.
        this.sessionSubscriptionStates.set(subscriptionKey, { ...state, syncedGeneration: null, syncing: false });
        void this.syncSessionSubscription(subscriptionKey);
      } else {
        this.sessionSubscriptionStates.delete(subscriptionKey);
        this.sessionSubscriptionOptions.delete(subscriptionKey);
      }
    }

    for (const [subscriptionKey, state] of this.auxiliarySubscriptionStates.entries()) {
      this.clearAuxiliarySubscriptionRetry(state);
      if (state.desired) {
        this.auxiliarySubscriptionStates.set(subscriptionKey, { ...state, syncedGeneration: null, syncing: false });
        void this.syncAuxiliarySubscription(subscriptionKey);
      } else {
        this.auxiliarySubscriptionStates.delete(subscriptionKey);
      }
    }
  }

  private async syncSessionSubscription(subscriptionKey: string) {
    const state = this.sessionSubscriptionStates.get(subscriptionKey);
    if (!state || state.syncing) {
      return;
    }

    state.syncing = true;
    try {
      while (this.sessionSubscriptionStates.get(subscriptionKey) === state) {
        const socketOpen = this.socket?.readyState === WebSocket.OPEN;
        const subscribed = state.syncedGeneration === this.connectionGeneration;
        if (!socketOpen) {
          if (!state.desired) {
            this.sessionSubscriptionStates.delete(subscriptionKey);
            this.sessionSubscriptionOptions.delete(subscriptionKey);
          }
          return;
        }
        if (state.desired === subscribed) {
          if (!state.desired) {
            this.sessionSubscriptionStates.delete(subscriptionKey);
            this.sessionSubscriptionOptions.delete(subscriptionKey);
          }
          return;
        }

        const generation = this.connectionGeneration;
        const subscribing = state.desired;
        try {
          await this.request(
            subscribing ? "session/subscribe" : "session/unsubscribe",
            subscribing
              ? {
                  sessionId: state.sessionId,
                  includeInitialQueue: state.options.includeInitialQueue,
                  profileId: state.options.profileId
                }
              : {
                  sessionId: state.sessionId,
                  profileId: state.options.profileId
                },
            SUBSCRIPTION_REQUEST_TIMEOUT_MS
          );
        } catch {
          if (generation !== this.connectionGeneration) {
            state.syncedGeneration = null;
            continue;
          }
          state.syncedGeneration = subscribing ? null : generation;
          this.scheduleSessionSubscriptionRetry(subscriptionKey, state, generation);
          return;
        }

        if (generation !== this.connectionGeneration) {
          state.syncedGeneration = null;
          continue;
        }
        state.retryAttempt = 0;
        state.syncedGeneration = subscribing ? generation : null;
      }
    } finally {
      state.syncing = false;
      const latest = this.sessionSubscriptionStates.get(subscriptionKey);
      const subscribed = latest?.syncedGeneration === this.connectionGeneration;
      if (
        latest &&
        !latest.retryTimer &&
        this.socket?.readyState === WebSocket.OPEN &&
        latest.desired !== subscribed
      ) {
        queueMicrotask(() => {
          void this.syncSessionSubscription(subscriptionKey);
        });
      }
    }
  }

  private clearSessionSubscriptionRetry(state: SessionSubscriptionState) {
    if (state.retryTimer) {
      clearTimeout(state.retryTimer);
      state.retryTimer = null;
    }
    state.retryAttempt = 0;
  }

  private scheduleSessionSubscriptionRetry(
    subscriptionKey: string,
    state: SessionSubscriptionState,
    generation: number
  ) {
    if (state.retryTimer || this.sessionSubscriptionStates.get(subscriptionKey) !== state) {
      return;
    }
    const delay = SUBSCRIPTION_RETRY_DELAYS[Math.min(state.retryAttempt, SUBSCRIPTION_RETRY_DELAYS.length - 1)];
    state.retryAttempt += 1;
    state.retryTimer = setTimeout(() => {
      state.retryTimer = null;
      if (
        this.sessionSubscriptionStates.get(subscriptionKey) !== state ||
        generation !== this.connectionGeneration ||
        this.socket?.readyState !== WebSocket.OPEN
      ) {
        return;
      }
      void this.syncSessionSubscription(subscriptionKey);
    }, delay);
  }

  private async syncAuxiliarySubscription(subscriptionKey: string) {
    const state = this.auxiliarySubscriptionStates.get(subscriptionKey);
    if (!state || state.syncing) {
      return;
    }

    state.syncing = true;
    try {
      while (this.auxiliarySubscriptionStates.get(subscriptionKey) === state) {
        const socketOpen = this.socket?.readyState === WebSocket.OPEN;
        const subscribed = state.syncedGeneration === this.connectionGeneration;
        if (!socketOpen) {
          if (!state.desired) {
            this.auxiliarySubscriptionStates.delete(subscriptionKey);
          }
          return;
        }
        if (state.desired === subscribed) {
          if (!state.desired) {
            this.auxiliarySubscriptionStates.delete(subscriptionKey);
          }
          return;
        }
        if (state.retryExhaustedGeneration === this.connectionGeneration) {
          return;
        }

        const generation = this.connectionGeneration;
        const subscribing = state.desired;
        const params = state.kind === "terminal" ? { terminalId: state.terminalId } : {};
        try {
          await this.request(
            state.kind === "global"
              ? subscribing
                ? "events/subscribe"
                : "events/unsubscribe"
              : subscribing
                ? "terminal/subscribe"
                : "terminal/unsubscribe",
            params,
            SUBSCRIPTION_REQUEST_TIMEOUT_MS
          );
        } catch {
          if (generation !== this.connectionGeneration) {
            state.syncedGeneration = null;
            continue;
          }
          state.syncedGeneration = subscribing ? null : generation;
          this.scheduleAuxiliarySubscriptionRetry(subscriptionKey, state, generation);
          return;
        }

        if (generation !== this.connectionGeneration) {
          state.syncedGeneration = null;
          continue;
        }
        this.clearAuxiliarySubscriptionRetry(state);
        state.syncedGeneration = subscribing ? generation : null;
      }
    } finally {
      state.syncing = false;
      const latest = this.auxiliarySubscriptionStates.get(subscriptionKey);
      const subscribed = latest?.syncedGeneration === this.connectionGeneration;
      if (
        latest &&
        !latest.retryTimer &&
        latest.retryExhaustedGeneration !== this.connectionGeneration &&
        this.socket?.readyState === WebSocket.OPEN &&
        latest.desired !== subscribed
      ) {
        queueMicrotask(() => {
          void this.syncAuxiliarySubscription(subscriptionKey);
        });
      }
    }
  }

  private clearAuxiliarySubscriptionRetry(state: AuxiliarySubscriptionState) {
    if (state.retryTimer) {
      clearTimeout(state.retryTimer);
      state.retryTimer = null;
    }
    state.retryAttempt = 0;
    state.retryExhaustedGeneration = null;
  }

  private scheduleAuxiliarySubscriptionRetry(
    subscriptionKey: string,
    state: AuxiliarySubscriptionState,
    generation: number
  ) {
    if (state.retryTimer || this.auxiliarySubscriptionStates.get(subscriptionKey) !== state) {
      return;
    }
    if (state.retryAttempt >= SUBSCRIPTION_RETRY_DELAYS.length) {
      state.retryExhaustedGeneration = generation;
      return;
    }
    const delay = SUBSCRIPTION_RETRY_DELAYS[state.retryAttempt];
    state.retryAttempt += 1;
    state.retryTimer = setTimeout(() => {
      state.retryTimer = null;
      if (
        this.auxiliarySubscriptionStates.get(subscriptionKey) !== state ||
        generation !== this.connectionGeneration ||
        this.socket?.readyState !== WebSocket.OPEN
      ) {
        return;
      }
      void this.syncAuxiliarySubscription(subscriptionKey);
    }, delay);
  }

  private retryExhaustedAuxiliarySubscriptions() {
    for (const [subscriptionKey, state] of this.auxiliarySubscriptionStates.entries()) {
      if (state.retryExhaustedGeneration !== this.connectionGeneration) {
        continue;
      }
      this.clearAuxiliarySubscriptionRetry(state);
      void this.syncAuxiliarySubscription(subscriptionKey);
    }
  }

  private invalidateSubscriptionAcks() {
    for (const state of this.sessionSubscriptionStates.values()) {
      this.clearSessionSubscriptionRetry(state);
      state.syncedGeneration = null;
    }
    for (const state of this.auxiliarySubscriptionStates.values()) {
      this.clearAuxiliarySubscriptionRetry(state);
      state.syncedGeneration = null;
    }
  }

  private startHeartbeat() {
    this.stopHeartbeat();
    this.heartbeatTimer = setInterval(() => {
      this.sendPing(true);
    }, HEARTBEAT_MS);
  }

  private stopHeartbeat() {
    if (this.heartbeatTimer) {
      clearInterval(this.heartbeatTimer);
      this.heartbeatTimer = null;
    }
  }

  private sendPing(expectPong = false) {
    const socket = this.socket;
    if (!socket || socket.readyState !== WebSocket.OPEN) {
      return false;
    }

    const payload: ClientEnvelope = {
      kind: "ping",
      nonce: makeRequestId()
    };
    try {
      socket.send(JSON.stringify(payload));
      if (expectPong) {
        this.startPongTimeout(socket);
      }
      return true;
    } catch {
      socket.close();
      return false;
    }
  }

  private startConnectTimeout(socket: WebSocket) {
    this.clearConnectTimeout();
    this.connectTimeoutTimer = setTimeout(() => {
      if (this.socket !== socket || socket.readyState !== WebSocket.CONNECTING) {
        return;
      }
      this.forceReconnect();
    }, CONNECT_TIMEOUT_MS);
  }

  private clearConnectTimeout() {
    if (this.connectTimeoutTimer) {
      clearTimeout(this.connectTimeoutTimer);
      this.connectTimeoutTimer = null;
    }
  }

  private startPongTimeout(socket: WebSocket) {
    this.clearPongTimeout();
    this.pongTimeoutTimer = setTimeout(() => {
      if (this.socket !== socket || socket.readyState !== WebSocket.OPEN) {
        return;
      }
      this.forceReconnect();
    }, PONG_TIMEOUT_MS);
  }

  private clearPongTimeout() {
    if (this.pongTimeoutTimer) {
      clearTimeout(this.pongTimeoutTimer);
      this.pongTimeoutTimer = null;
    }
  }

  private forceReconnect() {
    if (typeof window === "undefined" || !this.hasConnectionDemand()) {
      return;
    }

    const socket = this.socket;
    this.socket = null;
    this.manualClose = false;
    this.stopHeartbeat();
    this.clearConnectTimeout();
    this.clearPongTimeout();
    this.invalidateSubscriptionAcks();
    this.setConnectionState(this.hasConnectedOnce ? "reconnecting" : "connecting");

    if (socket && socket.readyState !== WebSocket.CLOSING && socket.readyState !== WebSocket.CLOSED) {
      try {
        socket.close();
      } catch {
        // The replacement connection below is the recovery path.
      }
    }

    this.ensureConnected();
  }

  private buildWebSocketUrl() {
    const url = new URL(appPath("/ws"), window.location.href);
    url.protocol = url.protocol === "https:" ? "wss:" : "ws:";
    if (this.compressionEnabled && typeof DecompressionStream === "function") {
      url.searchParams.set("compression", "gzip");
    }
    return url.toString();
  }

  private setConnectionState(state: WsConnectionState) {
    if (this.connectionState === state) {
      return;
    }

    this.connectionState = state;
    for (const listener of this.connectionStateListeners) {
      listener(state);
    }
  }
}
