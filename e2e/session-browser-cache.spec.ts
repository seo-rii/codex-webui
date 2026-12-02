import { readFile } from "node:fs/promises";
import { expect, test } from "@playwright/test";
import ts from "typescript";

test("pruning upgrades the browser cache and keeps the newest unexpired lists", async ({ page }) => {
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
