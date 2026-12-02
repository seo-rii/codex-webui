import { base } from "$app/paths";
import { clearSessionBrowserCache } from "$lib/session-browser-cache";

type AppVersionPayload = {
  version?: string;
};

function appVersionUrl() {
  const prefix = base || "";
  return `${prefix}/_app/version.json?cwui_v=${Date.now()}`;
}

function normalizeVersionPayload(payload: AppVersionPayload) {
  return String(payload.version ?? "").trim();
}

async function readCurrentAppVersion() {
  const response = await fetch(appVersionUrl(), {
    cache: "no-store",
    credentials: "include",
    headers: {
      accept: "application/json"
    }
  });
  if (!response.ok) {
    return null;
  }

  const payload = (await response.json()) as AppVersionPayload;
  const version = normalizeVersionPayload(payload);
  return version || null;
}

async function clearControlledCacheStorage(scopeKey: string) {
  if (!("caches" in window)) {
    return;
  }

  try {
    const keys = await window.caches.keys();
    const prefix = `${scopeKey}:codex-webui-shell-`;
    await Promise.all(keys.filter((key) => key.startsWith(prefix)).map((key) => window.caches.delete(key)));
  } catch {
    // CacheStorage is best-effort and may be blocked in hardened browser profiles.
  }
}

async function unregisterScopedServiceWorkers(scopeUrl: URL) {
  if (!("serviceWorker" in navigator)) {
    return;
  }

  try {
    const registrations = await navigator.serviceWorker.getRegistrations();
    await Promise.all(
      registrations
        .filter((registration) => registration.scope === scopeUrl.href)
        .map((registration) => registration.unregister())
    );
  } catch {
    // A failed unregister should not block the hard reload fallback.
  }
}

async function checkAppVersionOnce() {
  const nextVersion = await readCurrentAppVersion();
  if (!nextVersion) {
    return;
  }

  const scopeUrl = new URL(`${base}/`, window.location.origin);
  const scopeKey = encodeURIComponent(scopeUrl.pathname);
  const versionKey = `codex-webui.app-version:${scopeKey}`;
  const flushKey = `codex-webui.app-version-flush:${scopeKey}`;
  const previousVersion = window.localStorage.getItem(versionKey);
  if (!previousVersion) {
    window.localStorage.setItem(versionKey, nextVersion);
    return;
  }

  if (previousVersion === nextVersion) {
    window.sessionStorage.removeItem(flushKey);
    return;
  }

  window.localStorage.setItem(versionKey, nextVersion);
  if (window.sessionStorage.getItem(flushKey) === nextVersion) {
    return;
  }

  window.sessionStorage.setItem(flushKey, nextVersion);
  await Promise.all([clearControlledCacheStorage(scopeKey), clearSessionBrowserCache(), unregisterScopedServiceWorkers(scopeUrl)]);
  window.location.reload();
}

export function startAppVersionGuard() {
  if (typeof window === "undefined") {
    return () => {};
  }

  let disposed = false;
  let checking = false;
  let interval: number | undefined;

  const run = () => {
    if (disposed || checking) {
      return;
    }
    checking = true;
    void checkAppVersionOnce()
      .catch(() => {
        // Version checks should never interrupt app startup or websocket recovery.
      })
      .finally(() => {
        checking = false;
      });
  };

  run();
  interval = window.setInterval(run, 60_000);

  const handleVisibilityChange = () => {
    if (document.visibilityState === "visible") {
      run();
    }
  };
  window.addEventListener("focus", run);
  document.addEventListener("visibilitychange", handleVisibilityChange);

  return () => {
    disposed = true;
    if (interval !== undefined) {
      window.clearInterval(interval);
    }
    window.removeEventListener("focus", run);
    document.removeEventListener("visibilitychange", handleVisibilityChange);
  };
}
