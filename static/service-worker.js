const scopePath = new URL(self.registration.scope).pathname;
const scopeKey = encodeURIComponent(scopePath);
const CACHE_PREFIX = `${scopeKey}:codex-webui-shell-`;
const CACHE_NAME = `${scopeKey}:codex-webui-shell-__CODEX_WEBUI_APP_VERSION__`;

function isNavigationRequest(request) {
  if (request.mode === "navigate") {
    return true;
  }

  const accept = request.headers.get("accept") ?? "";
  return request.method === "GET" && request.destination === "" && accept.includes("text/html");
}

function isStaticAssetRequest(request) {
  return ["script", "style", "image", "font", "manifest"].includes(request.destination);
}

function isDynamicEndpoint(url) {
  return url.pathname.includes("/api/") || url.pathname.endsWith("/ws") || url.pathname.endsWith("/_app/version.json");
}

function isResponseInsideScope(response) {
  try {
    const url = new URL(response.url);
    return url.origin === self.location.origin && url.pathname.startsWith(scopePath);
  } catch {
    return false;
  }
}

function openShellCache() {
  return caches.open(CACHE_NAME).catch(() => undefined);
}

function storeResponse(event, cache, key, response) {
  if (cache) {
    event.waitUntil(cache.put(key, response.clone()).catch(() => {}));
  }
}

self.addEventListener("install", (event) => {
  self.skipWaiting();
  event.waitUntil(
    caches.open(CACHE_NAME).then((cache) =>
      cache.addAll([
        self.registration.scope,
        new URL("manifest.webmanifest", self.registration.scope).toString(),
        new URL("apple-touch-icon.png", self.registration.scope).toString(),
        new URL("icon-192.png", self.registration.scope).toString(),
        new URL("icon-512.png", self.registration.scope).toString()
      ])
    ).catch(() => {})
  );
});

self.addEventListener("activate", (event) => {
  event.waitUntil(
    caches.keys().then((keys) =>
      Promise.all(
        keys.filter((key) => key.startsWith(CACHE_PREFIX) && key !== CACHE_NAME).map((key) => caches.delete(key))
      )
    ).catch(() => {}).then(() => self.clients.claim())
  );
});

self.addEventListener("fetch", (event) => {
  const { request } = event;
  if (request.method !== "GET") {
    return;
  }

  const url = new URL(request.url);
  if (url.origin !== self.location.origin) {
    return;
  }

  if (!url.pathname.startsWith(scopePath) || isDynamicEndpoint(url)) {
    return;
  }

  if (isNavigationRequest(request)) {
    event.respondWith(
      openShellCache().then(async (cache) => {
        try {
          const response = await fetch(request, { cache: "no-store", credentials: "include" });
          if (response.redirected && !isResponseInsideScope(response)) {
            return Response.redirect(response.url, 302);
          }
          if (response.ok && isResponseInsideScope(response)) {
            storeResponse(event, cache, self.registration.scope, response);
          }
          return response;
        } catch {
          return (await cache?.match(request).catch(() => undefined))
            || (await cache?.match(self.registration.scope).catch(() => undefined))
            || Response.error();
        }
      })
    );
    return;
  }

  if (!isStaticAssetRequest(request)) {
    return;
  }

  event.respondWith(
    openShellCache().then(async (cache) => {
      const isShellMetadata =
        url.pathname.endsWith("/service-worker.js") ||
        url.pathname.endsWith("/manifest.webmanifest") ||
        url.pathname.endsWith("/_app/env.js");
      const cached = isShellMetadata ? null : await cache?.match(request).catch(() => undefined);
      if (cached && url.pathname.startsWith(`${scopePath}_app/immutable/`)) {
        return cached;
      }
      const networkPromise = fetch(request, { credentials: "include" })
        .then((response) => {
          if (response.ok && !response.redirected && !isShellMetadata) {
            storeResponse(event, cache, request, response);
          }
          return response;
        })
        .catch(() => null);

      if (cached) {
        event.waitUntil(networkPromise);
        return cached;
      }

      return (await networkPromise) || Response.error();
    })
  );
});
