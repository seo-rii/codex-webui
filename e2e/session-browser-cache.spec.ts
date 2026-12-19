import { readFile } from "node:fs/promises";
import { expect, test } from "@playwright/test";
import ts from "typescript";

test.beforeEach(async ({ page }) => {
  const source = await readFile("src/lib/session-browser-cache.ts", "utf8");
  const { outputText } = ts.transpileModule(source, {
    compilerOptions: { module: ts.ModuleKind.ESNext, target: ts.ScriptTarget.ES2022 }
  });
  await page.route("http://localhost/cache-test/**", (route) =>
    route.request().url().endsWith("cache.js")
      ? route.fulfill({ contentType: "text/javascript", body: outputText })
      : route.fulfill({ contentType: "text/html", body: "<!doctype html>" })
  );
  await page.goto("http://localhost/cache-test/");
});

test("a blocked upgrade delays the first list read by at most 50 ms without expiring detail reads or writes", async ({ page }) => {
  await page.clock.install({ time: new Date("2026-01-01") });
  await page.clock.pauseAt(new Date("2026-01-02"));
  const pending = await page.evaluateHandle(async () => {
    // Hold a v1 connection open so the cache cannot upgrade to v2.
    const blocker = await new Promise<IDBDatabase>((resolve, reject) => {
      const open = indexedDB.open("codex-webui-browser-cache", 1);
      open.onsuccess = () => resolve(open.result);
      open.onerror = () => reject(open.error);
    });
    const upgrading = new Promise<void>((resolve) => { blocker.onversionchange = () => resolve(); });
    const modulePath = "./cache.js";
    const cache = await import(modulePath);
    const status = { list: "pending", detail: "pending", write: "pending" };
    const done = Promise.all([
      cache.readSessionListCache("first").then((value: unknown) => { status.list = value === null ? "miss" : "hit"; }),
      cache.readSessionDetailCache("thread").then(() => { status.detail = "done"; }),
      cache.writeSessionListCache("fresh", { sessions: [] }, "v2").then(() => { status.write = "done"; })
    ]);
    await upgrading;
    return { blocker, status, done };
  });
  await page.clock.runFor(49);
  expect(await pending.evaluate(({ status }) => status.list)).toBe("pending");
  await page.clock.runFor(1);
  expect(await pending.evaluate(({ status }) => status)).toEqual({ list: "miss", detail: "pending", write: "pending" });
  await pending.evaluate(async ({ blocker, done }) => {
    blocker.close();
    await done;
  });
  expect(await pending.evaluate(({ status }) => status)).toEqual({ list: "miss", detail: "done", write: "done" });
});

test("a fast list hit validates immediately and a concurrent write wins over a stale IndexedDB get", async ({ page }) => {
  await page.clock.install({ time: new Date("2026-01-01") });
  await page.clock.pauseAt(new Date("2026-01-02"));
  const versions = await page.evaluate(async () => {
    // A separate module instance shares IndexedDB but starts with its own empty memory cache.
    const seedPath = "./seed/cache.js";
    const seed = await import(seedPath);
    await seed.writeSessionListCache("fast", { sessions: [] }, "cached");
    await seed.writeSessionListCache("race", { sessions: [] }, "stale");
    const modulePath = "./cache.js";
    const cache = await import(modulePath);
    const fast = await cache.readSessionListCache("fast");
    const pendingRead = cache.readSessionListCache("race");
    await cache.writeSessionListCache("race", { sessions: [] }, "current");
    const raced = await pendingRead;
    const memory = await cache.readSessionListCache("race");
    return [fast?.version, raced?.version, memory?.version];
  });
  expect(versions).toEqual(["cached", "current", "current"]);
});

test("pruning upgrades the browser cache and keeps the newest unexpired lists", async ({ page }) => {
  await page.evaluate(async () => {
    const initialized = indexedDB.open("codex-webui-browser-cache", 1);
    initialized.onupgradeneeded = () => {
      const lists = initialized.result.createObjectStore("session-lists", { keyPath: "key" });
      initialized.result.createObjectStore("session-details", { keyPath: "key" });
      const now = Date.now();
      for (let i = 0; i < 46; i++) {
        lists.put({
          key: String(i),
          savedAt: now - (i < 4 ? 3_600_000 : 60_000) + i,
          version: "v1",
          payload: { sessions: [] }
        });
      }
    };
    await new Promise<void>((resolve, reject) => {
      initialized.onsuccess = () => {
        initialized.result.close();
        resolve();
      };
      initialized.onerror = () => reject(initialized.error);
    });

    const getAll = IDBObjectStore.prototype.getAll;
    IDBObjectStore.prototype.getAll = function (...args) {
      document.documentElement.dataset.readAllPayloads = "true";
      return getAll.apply(this, args);
    };
    const modulePath = "./cache.js";
    const cache = await import(modulePath);
    await cache.writeSessionListCache("46", { sessions: [] }, "v2");
  });

  await expect.poll(() => page.evaluate(async () => {
    const open = indexedDB.open("codex-webui-browser-cache");
    return new Promise<number[]>((resolve, reject) => {
      open.onsuccess = () => {
        const db = open.result;
        const keys = db.transaction("session-lists").objectStore("session-lists").getAllKeys();
        keys.onsuccess = () => resolve(keys.result.map(Number).sort((a, b) => a - b));
        keys.onerror = () => reject(keys.error);
        db.close();
      };
      open.onerror = () => reject(open.error);
    });
  })).toEqual(Array.from({ length: 40 }, (_, i) => i + 7));
  await expect(page.locator("html")).not.toHaveAttribute("data-read-all-payloads", "true");
});
