import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import test from "node:test";
import vm from "node:vm";

const script = await readFile(new URL("../static/service-worker.js", import.meta.url), "utf8");
const scope = "https://example.test/tools/";

function worker(caches, fetch) {
  const handlers = new Map();
  const self = {
    registration: { scope },
    location: new URL(scope),
    clients: { claim() {} },
    addEventListener: (type, handler) => handlers.set(type, handler)
  };
  vm.runInNewContext(script, { self, caches, fetch, URL, Response });
  return {
    activate() {
      let done;
      handlers.get("activate")({ waitUntil(promise) { done = promise; } });
      return done;
    },
    async request(path, destination) {
      const url = new URL(path, scope).href;
      const request = {
        url, method: "GET", destination,
        mode: destination === "document" ? "navigate" : "cors",
        headers: new Headers()
      };
      let response;
      const work = [];
      handlers.get("fetch")({
        request,
        respondWith(promise) { response = promise; },
        waitUntil(promise) { work.push(promise); }
      });
      const result = await response;
      for (const task of work) {
        await task;
      }
      return result;
    }
  };
}

test("immutable bundles use the cached response without contacting the network again", async () => {
  const entries = new Map();
  const cache = {
    match: async (request) => entries.get(request.url),
    put: async (request, response) => entries.set(request.url, response)
  };
  let requests = 0;
  const runtime = worker({ open: async () => cache }, async () => new Response(String(++requests)));
  const path = "_app/immutable/entry/app.hash.js";
  assert.equal(await (await runtime.request(path, "script")).text(), "1");
  assert.equal(await (await runtime.request(path, "script")).text(), "1");
  assert.equal(requests, 1);
});

test("mutable assets still revalidate a cache hit", async () => {
  let stored = "v1";
  const cache = {
    match: async () => new Response(stored),
    put: async (_request, response) => { stored = await response.text(); }
  };
  const runtime = worker({ open: async () => cache }, async () => new Response("v2"));
  assert.equal(await (await runtime.request("icon-192.png", "image")).text(), "v1");
  assert.equal(stored, "v2");
});

test("successful navigation and asset responses survive cache failures", async () => {
  const reject = async () => { throw new Error("storage unavailable"); };
  for (const caches of [{ open: reject }, { open: async () => ({ match: reject, put: reject }) }]) {
    const runtime = worker(caches, async (request) => {
      const response = new Response("from network");
      Object.defineProperty(response, "url", { value: request.url });
      return response;
    });
    for (const [path, destination] of [["", "document"], ["_app/immutable/chunks/chunk.hash.js", "script"]]) {
      const result = await runtime.request(path, destination);
      assert.equal(await result.text(), "from network");
    }
  }
});

test("activation retires only previous shell versions belonging to this scope", async () => {
  const local = "%2Ftools%2F:codex-webui-shell-";
  const kept = [
    local + "__CODEX_WEBUI_APP_VERSION__",
    "%2Ftools%2Fnested%2F:codex-webui-shell-1",
    "codex-webui-shell-legacy",
    "unrelated-app"
  ];
  const keys = new Set([local + "old", ...kept]);
  await worker({ keys: async () => [...keys], delete: async (key) => keys.delete(key) }).activate();
  assert.deepEqual([...keys], kept);
});
