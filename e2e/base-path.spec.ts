import fs from "node:fs";
import path from "node:path";
import { pathToFileURL } from "node:url";

import { expect, test, type Page, type WebSocketRoute } from "@playwright/test";

const DEV_BYPASS_COOKIE = {
  name: "dev_bypass_waf",
  value: "seorii_bypass_token_is_this"
};

test.beforeEach(async ({ baseURL, context }) => {
  if (!baseURL) {
    throw new Error("Expected Playwright baseURL to be configured.");
  }

  await context.addCookies([
    {
      ...DEV_BYPASS_COOKIE,
      url: baseURL
    }
  ]);
});

test("builds only the static shell artifacts used by the rust gateway", async () => {
  const projectRoot = process.cwd();
  const staticDir = path.join(projectRoot, "build", "static");

  for (const htmlName of ["index.html", "200.html"]) {
    const htmlPath = path.join(staticDir, htmlName);
    expect(fs.existsSync(htmlPath)).toBeTruthy();
    expect(fs.readFileSync(htmlPath, "utf8")).not.toContain("%lang%");
    expect(fs.readFileSync(htmlPath, "utf8")).not.toContain("%dir%");
  }

  expect(fs.existsSync(path.join(staticDir, "login.html"))).toBeFalsy();

  expect(fs.existsSync(path.join(projectRoot, "build", "internal", "index.js"))).toBeFalsy();
  expect(fs.existsSync(path.join(projectRoot, ".svelte-kit", "output", "server", "entries", "endpoints"))).toBeFalsy();
});

test("restores the stored theme before the app bundle loads", async ({ page }) => {
  await page.emulateMedia({ colorScheme: "light" });
  await page.addInitScript(() => localStorage.setItem("codex-webui.theme-mode", "dark"));
  const blocked: string[] = [];
  page.on("console", (message) => {
    if (message.type() === "error" && /inline script.*content security policy/i.test(message.text())) {
      blocked.push(message.text());
    }
  });
  let releaseScripts!: () => void;
  const waitForTheme = new Promise<void>((resolve) => { releaseScripts = resolve; });
  await page.route(/\/_app\/immutable\/.*\.js(?:\?|$)/u, async (route) => {
    await waitForTheme;
    await route.continue();
  });
  try {
    await page.goto("/", { waitUntil: "commit" });
    await expect(page.locator("html")).toHaveAttribute("data-theme", "dark");
    await expect(page.locator('meta[name="theme-color"]')).toHaveAttribute("content", "#0b1220");
  } finally {
    releaseScripts();
  }
  await expect(page.getByTestId("login-form")).toBeVisible();
  await expect(page.locator("html")).toHaveAttribute("data-theme", "dark");
  expect(blocked).toEqual([]);
});

test("serves the static shell under a base path and keeps login state after reload", async ({ baseURL, page }) => {
  if (!baseURL) {
    throw new Error("Expected Playwright baseURL to be configured.");
  }

  const basePath = new URL(baseURL).pathname.replace(/\/$/u, "");
  const observedUrls = new Set<string>();
  page.on("request", (request) => {
    observedUrls.add(request.url());
  });

  await page.goto("/");
  await expect(page.getByTestId("login-form")).toBeVisible();

  await page.getByTestId("login-password").fill(process.env.CODEX_WEBUI_E2E_PASSWORD ?? "test");
  const loginRequestPromise = page.waitForRequest(
    (request) => request.method() === "POST" && request.url().endsWith(`${basePath}/api/auth/login`)
  );
  const loginResponsePromise = page.waitForResponse(
    (response) => response.request().method() === "POST" && response.url().endsWith(`${basePath}/api/auth/login`)
  );
  await page.getByTestId("login-submit").click();

  const [loginRequest, loginResponse] = await Promise.all([loginRequestPromise, loginResponsePromise]);
  expect(loginResponse.ok()).toBeTruthy();
  expect(new URL(loginRequest.url()).pathname).toBe(`${basePath}/api/auth/login`);

  await expect(page.getByTestId("workspace-shell")).toBeVisible();
  expect(new URL(page.url()).pathname).toBe(`${basePath}/`);
  expect([...observedUrls].some((url) => url.includes(`${basePath}/_app/immutable/`))).toBeTruthy();

  await page.reload();
  await expect(page.getByTestId("workspace-shell")).toBeVisible();
});

async function login(page: Page) {
  await page.goto("/");
  await page.getByTestId("login-password").fill(process.env.CODEX_WEBUI_E2E_PASSWORD ?? "test");
  await page.getByTestId("login-submit").click();
  await expect(page.getByTestId("workspace-shell")).toBeVisible();
}

function writeSession(codexHome: string, events: unknown[][]) {
  const timestamp = Date.parse("2026-05-03T00:00:00Z").toString(16).padStart(12, "0");
  const sessionId = `${timestamp.slice(0, 8)}-${timestamp.slice(8)}-7${crypto.randomUUID().slice(15)}`;
  const directory = path.join(codexHome, "sessions", "2026", "05", "03");
  const rollout = path.join(directory, `rollout-2026-05-03T00-00-00-${sessionId}.jsonl`);
  const records = [
    ["session_meta", { id: sessionId, cwd: process.cwd(), timestamp: "2026-05-03T00:00:00Z" }],
    ...events
  ];
  fs.mkdirSync(directory, { recursive: true });
  fs.writeFileSync(rollout, records.map(([type, payload], i) =>
    JSON.stringify({ timestamp: new Date(Date.UTC(2026, 4, 3, 0, 0, i)).toISOString(), type, payload })
  ).join("\n") + "\n");
  return { sessionId, rollout };
}

test("loads historical commands only when their rows are opened", async ({ page, baseURL }, testInfo) => {
  const prompt = "Inspect the historical request";
  const final = "Finished checking the historical request";
  const progress = "Checking the recorded command";
  const command = "echo history-marker";
  const output = "recorded command output";
  const { sessionId, rollout } = writeSession(testInfo.config.metadata.codexHome, [
    ["event_msg", { type: "task_started", turn_id: "history-turn" }],
    ["event_msg", { type: "user_message", message: prompt }],
    ["event_msg", { type: "agent_message", phase: "commentary", message: progress }],
    ["response_item", { type: "function_call", name: "exec_command", call_id: "history-call", arguments: JSON.stringify({ cmd: command }) }],
    ["response_item", { type: "function_call_output", call_id: "history-call", output }],
    ["response_item", { type: "message", role: "assistant", phase: "final_answer", content: [{ type: "output_text", text: final }] }],
    ["event_msg", { type: "task_complete", turn_id: "history-turn" }]
  ]);

  const reads: string[] = [];
  page.on("websocket", (socket) => socket.on("framesent", ({ payload }) => {
    if (typeof payload !== "string") return;
    const request = JSON.parse(payload);
    if (request.params?.sessionId === sessionId &&
        ["session/turn/get", "session/itemDetail/get"].includes(request.method)) {
      reads.push(request.method);
    }
  }));
  try {
    await login(page);
    await page.goto(`${baseURL}/?session=${sessionId}`);
    const turn = page.locator('[data-turn-id="history-turn"]');
    await expect(turn.getByText(final, { exact: true })).toBeVisible();
    await expect(turn.getByText(prompt, { exact: true })).toBeVisible();
    const history = turn.getByRole("button", { name: /2 work items/i });
    const row = turn.getByRole("button", { name: new RegExp(command) });
    await expect(turn.getByText(progress, { exact: true })).toHaveCount(0);
    await expect(row).toHaveCount(0);
    expect(reads).toEqual([]);
    await history.click();
    await expect(row).toBeVisible();
    await expect(turn.getByText(progress, { exact: true })).toBeVisible();
    await expect(turn.getByText(final, { exact: true })).toHaveCount(1);
    await expect(turn.locator(".turn-card-expand").getByText(final, { exact: true })).toHaveCount(0);
    await expect(turn.getByText(output, { exact: true })).toHaveCount(0);
    expect(reads).toEqual(["session/turn/get"]);
    await row.click();
    await expect(turn.getByText(output, { exact: true })).toBeVisible();
    await history.click();
    await history.click();
    await expect(row).toBeVisible();
    expect(reads).toEqual(["session/turn/get", "session/itemDetail/get"]);
    await page.reload();
    await expect(turn.getByText(final, { exact: true })).toBeVisible();
    await expect(history).toBeVisible();
    await expect(row).toHaveCount(0);
    expect(reads).toEqual(["session/turn/get", "session/itemDetail/get"]);
  } finally {
    fs.unlinkSync(rollout);
  }
});

test.describe("optional Markdown highlighting", () => {
  test.use({ serviceWorkers: "block" });

  test("code in collapsed history remains copyable if the highlighter fails to load", async ({ page, baseURL }, testInfo) => {
    const code = 'const example = "<card>";';
    const { sessionId, rollout } = writeSession(testInfo.config.metadata.codexHome, [
      ["event_msg", { type: "task_started", turn_id: "example" }],
      ["event_msg", { type: "user_message", message: "Check my example" }],
      ["event_msg", { type: "agent_message", phase: "commentary", message: `~~~js\n${code}\n~~~` }],
      ["event_msg", { type: "agent_message", phase: "final_answer", message: "Example checked" }],
      ["event_msg", { type: "task_complete", turn_id: "example" }]
    ]);
    try {
      await login(page);
      await page.goto(`${baseURL}/?session=${sessionId}`);
      const turn = page.locator('[data-turn-id="example"]');
      await expect(turn.getByTestId("final-reply")).toContainText("Example checked");
      await expect(turn.locator("pre code")).toHaveCount(0);
      const copied = await page.evaluateHandle(() => {
        let text = "";
        Object.defineProperty(navigator, "clipboard", {
          value: { writeText: async (value: string) => { text = value; } }
        });
        return () => text;
      });
      const chunk = /\/_app\/immutable\/chunks\/.*\.js(?:\?|$)/u;
      await page.route(chunk, (route) => route.abort());
      const failed = page.waitForEvent("requestfailed", (request) => chunk.test(request.url()));
      await turn.getByRole("button", { name: /1 work item/i }).click();
      await failed;
      await expect(turn.locator("pre code")).toHaveText(code);
      await turn.locator("button[data-copy-code]").click();
      await expect.poll(() => copied.evaluate((read) => read())).toBe(code);
    } finally {
      fs.unlinkSync(rollout);
    }
  });
});

test("streaming paints a burst once, saves drafts during activity and never repaints over a completion", async ({ page, baseURL }, testInfo) => {
  await login(page);
  const { sessionId, rollout } = writeSession(testInfo.config.metadata.codexHome, [
    ["event_msg", { type: "task_started", turn_id: "start" }],
    ["event_msg", { type: "user_message", message: "Previous question" }],
    ["event_msg", { type: "agent_message", phase: "final_answer", message: "Previous response" }],
    ["event_msg", { type: "task_complete", turn_id: "start", last_agent_message: "Previous response" }]
  ]);
  const turnId = "streaming-turn";
  const item = { id: "answer", type: "agentMessage", phase: "final_answer", text: "Start" };
  const saves: string[] = [];
  let client: WebSocketRoute;
  await page.routeWebSocket(/\/ws(?:\?|$)/u, (socket) => {
    const server = socket.connectToServer();
    socket.onMessage((message) => {
      const request = JSON.parse(String(message));
      if (request.params?.sessionId === sessionId) {
        if (request.method === "session/subscribe") client = socket;
        if (request.method === "session/draft/save") saves.push(request.params.draft);
      }
      server.send(message);
    });
  });
  const notify = (method: string, params: object) => client.send(JSON.stringify({
    kind: "event", sessionId, event: { kind: "notification", method, params }
  }));
  const delta = (text: string) => notify("item/agentMessage/delta", { turnId, itemId: item.id, delta: text });
  try {
    await page.clock.install();
    await page.goto(`${baseURL}/?session=${sessionId}`);
    await expect(page.locator('[data-turn-id="start"] .final-reply')).toContainText("Previous response");
    await expect.poll(() => Boolean(client)).toBe(true);
    // Settle startup timers before introducing a synthetic turn.
    await page.clock.pauseAt(new Date(Date.now() + 5_000));
    await page.clock.runFor(100);
    notify("turn/started", { turn: { id: turnId, status: "inProgress", items: [] } });
    notify("item/started", { turnId, item });
    const reply = page.locator(`[data-turn-id="${turnId}"] .final-reply .markdown-body`);
    await page.clock.runFor(32);
    await expect(reply).toHaveText(item.text);

    const paints = await reply.evaluateHandle((element) => {
      let count = 0;
      const observer = new MutationObserver(() => count++);
      observer.observe(element, { childList: true, characterData: true, subtree: true });
      return () => { observer.disconnect(); return count; };
    });
    const burst = Array.from({ length: 40 }, (_, index) => ` chunk${index}`);
    for (const text of burst) delta(text);
    await page.clock.runFor(32);
    await expect(reply).toHaveText(item.text + burst.join(""));
    expect(await paints.evaluate((count) => count())).toBe(1);

    const draft = "Keep my next question";
    await page.locator(".composer-textarea").fill(draft);
    for (let step = 0; step < 6; step++) {
      delta(" more");
      await page.clock.runFor(60);
    }
    await expect.poll(() => saves).toEqual([draft]);
    delta(" still writing");
    await page.clock.runFor(400);

    // Complete while a partial update is waiting for the next animation frame.
    delta(" obsolete");
    const complete = { ...item, text: "Confirmed final answer" };
    notify("item/completed", { turnId, item: complete });
    notify("turn/completed", { turn: { id: turnId, status: "completed", items: [complete] } });
    await expect(reply).toHaveText(complete.text);
    await page.clock.runFor(32);
    await expect(reply).toHaveText(complete.text);
    expect(saves).toEqual([draft]);
  } finally {
    fs.unlinkSync(rollout);
  }
});

test("a delayed reconnect snapshot and partial stream cannot hide the completed reply", async ({ page, baseURL }, testInfo) => {
  await login(page);
  const { sessionId, rollout } = writeSession(testInfo.config.metadata.codexHome, [
    ["event_msg", { type: "task_started", turn_id: "legacy" }],
    ["event_msg", { type: "user_message", message: "Check the results" }],
    ["event_msg", { type: "agent_message", phase: "commentary", message: "Still checking" }],
    ["event_msg", { type: "agent_message", phase: "commentary", message: "Legacy answer" }],
    ["event_msg", { type: "task_complete", turn_id: "legacy", last_agent_message: null }]
  ]);
  const turnId = "reconnected-turn";
  const answer = "The completed answer is visible";
  const turn = { id: turnId, status: "completed", error: null, startedAt: Date.now(), items: [] };
  const final = { id: `${turnId}:agent-complete:100`, type: "agentMessage",
    phase: "final_answer", completionLineage: "confirmed", text: answer };
  let client: WebSocketRoute;
  let initialDetail: Record<string, unknown>;
  let delayedRead: string | undefined;
  let olderCompletion: string | undefined;
  let reconnect = false;
  const notify = (method: string, params: Record<string, unknown>, sequence: number) => {
    client.send(JSON.stringify({ kind: "event", sessionId, event: {
      kind: "notification", method, params, streamEpoch: "reconnected", streamSequence: sequence
    }}));
  };

  // Keep authentication and the first history read real. Delay both a detail
  // snapshot and an older completion read across a repeated turn/completed.
  await page.addInitScript(() => { Object.defineProperty(window, "DecompressionStream", { value: undefined }); });
  await page.routeWebSocket(/\/ws(?:\?|$)/u, (socket) => {
    const server = socket.connectToServer();
    let initialReadId: string;
    socket.onMessage((message) => {
      const request = JSON.parse(String(message));
      if (request.params?.sessionId === sessionId) {
        client = socket;
        if (request.method === "session/get") {
          if (reconnect) {
            delayedRead = request.id;
            return;
          }
          initialReadId = request.id;
        }
        if (reconnect && request.method === "session/latestCompletedTurn/get" &&
            (request.params.expectedTurnId === turnId || (olderCompletion && !request.params.expectedTurnId))) {
          if (request.params.expectedTurnId === turnId) {
            olderCompletion = request.id;
            return;
          }
          socket.send(JSON.stringify({ kind: "response", id: request.id, ok: true, result: {
            turnId, turn: { ...turn, items: [final] }, turnPosition: 1, completionVersion: "done",
            threadStatus: "completed", threadUpdatedAt: Date.now(), sourceStable: true, settled: true, expectedTurnReady: true
          }}));
          return;
        }
      }
      server.send(message);
    });
    server.onMessage((message) => {
      const response = JSON.parse(String(message));
      if (initialReadId && response.id === initialReadId) initialDetail = response.result;
      socket.send(message);
    });
  });
  try {
    await page.goto(`${baseURL}/?session=${sessionId}`);
    const legacy = page.locator('[data-turn-id="legacy"]');
    await expect(legacy.getByText("Legacy answer", { exact: true })).toBeVisible();
    await expect(legacy.getByText("Still checking")).toHaveCount(0);
    await expect.poll(() => Boolean(initialDetail)).toBe(true);
    reconnect = true;
    notify("turn/completed", { turn }, 1);
    notify("thread/tokenUsage/updated", {}, 3);
    const latest = page.locator(`[data-turn-id="${turnId}"]`);
    await expect.poll(() => olderCompletion).toBeTruthy();
    // A missing turn id requests the general tail, which is not deduplicated
    // against the in-flight targeted lookup above.
    notify("turn/completed", {}, 4);
    await expect(latest.getByText(answer, { exact: true })).toBeVisible();
    client!.send(JSON.stringify({ kind: "response", id: olderCompletion, ok: true, result: {
      turnId, turn: { ...turn, items: [{ ...final, text: "Outdated completion from a slower earlier read", completionLineage: "earlier" }] },
      turnPosition: 1, completionVersion: "earlier", threadStatus: "completed", threadUpdatedAt: turn.startedAt,
      sourceStable: true, settled: true, expectedTurnReady: true
    }}));
    await expect.poll(() => delayedRead).toBeTruthy();
    client!.send(JSON.stringify({ kind: "response", id: delayedRead, ok: true, result: {
      ...initialDetail!, streamEpoch: "reconnected", streamSequence: 3,
      thread: { ...(initialDetail!.thread as object), turns: [
        { ...turn, items: [{ type: "userMessage", id: "question", text: "Reconnected prompt" }] }
      ] }
    }}));
    await expect(latest.getByText("Reconnected prompt")).toBeVisible();
    await expect(latest.getByText(answer, { exact: true })).toBeVisible();
    notify("item/started", { turnId, item: { type: "agentMessage", id: "native", phase: "final_answer", text: "" } }, 5);
    notify("item/agentMessage/delta", { turnId, itemId: "native", delta: "The completed" }, 6);
    notify("item/completed", { turnId, item: { type: "agentMessage", id: "native", phase: "final_answer", text: answer } }, 7);
    notify("item/agentMessage/delta", { turnId, itemId: "native", delta: "answer is visible" }, 8);
    notify("item/completed", { turnId, item: { id: "work", type: "agentMessage", phase: "commentary", text: "Late progress" } }, 9);
    const history = latest.getByRole("button", { name: /1 work item/i });
    await expect(history).toBeVisible();
    await expect(latest.getByText(answer, { exact: true })).toBeVisible();
    await history.click();
    await expect(latest.getByText("Late progress", { exact: true })).toBeVisible();
    await expect(latest.locator(".turn-card-expand").getByText(answer)).toHaveCount(0);
    await history.click();
    await expect(latest.getByText(answer, { exact: true })).toBeVisible();
    await expect(latest.getByTestId("final-reply")).toContainText(answer);
    await page.setViewportSize({ width: 390, height: 620 });
    await page.locator(".composer-textarea").fill("Multiline draft\n".repeat(9));
    await expect.poll(() => page.locator(".composer-textarea").evaluate((node) => node.clientHeight)).toBeGreaterThan(180);
    await expect.poll(() => page.evaluate(() => {
      const reply = document.querySelector('[data-turn-id="reconnected-turn"] [data-testid="final-reply"]');
      const composer = document.querySelector(".composer-panel");
      return reply && composer && reply.getBoundingClientRect().bottom <= composer.getBoundingClientRect().top;
    })).toBe(true);
    const menu = page.locator(".workspace-open-trigger");
    await menu.click();
    await expect(page.locator(".workspace-open-menu").getByRole("button", { name: "Archive thread" })).toBeVisible();
    await page.keyboard.press("Escape");
    await expect(menu).toHaveAttribute("aria-expanded", "false");
  } finally {
    fs.unlinkSync(rollout);
  }
});

test("opens local media on demand and keeps the original download and source available", async ({ page, baseURL }, testInfo) => {
  await login(page);
  const directory = fs.mkdtempSync(path.resolve(".data", "media-"));
  const href = (name: string) => pathToFileURL(path.join(directory, name)).pathname;
  const png = "테스트 #1.png";
  const icon = fs.readFileSync(path.resolve("static/icon-512.png"));
  fs.writeFileSync(path.join(directory, png), icon);
  const guide = "![Vector](chart.svg)\n\n<em>literal</em>\n\n~~~js\nconst value = 42;\n~~~";
  fs.writeFileSync(path.join(directory, "guide.md"), guide);
  fs.writeFileSync(path.join(directory, "chart.svg"), '<svg xmlns="http://www.w3.org/2000/svg" width="1200" height="500"></svg>');
  fs.writeFileSync(path.join(directory, "damaged.png"), "not an image");
  const large = path.join(directory, "large.png");
  fs.writeFileSync(large, "");
  fs.truncateSync(large, 33 * 1024 * 1024);
  // 100 ms of 8-bit mono PCM at 8 kHz.
  fs.writeFileSync(path.join(directory, "sample.wav"), Buffer.concat([
    Buffer.from("524946464403000057415645666d74201000000001000100401f0000401f0000010008006461746120030000", "hex"),
    Buffer.alloc(800, 128)
  ]));
  const { sessionId, rollout } = writeSession(testInfo.config.metadata.codexHome, [
    ["event_msg", { type: "task_started", turn_id: "media" }],
    ["event_msg", { type: "user_message", message: "Inspect these files" }],
    ["event_msg", { type: "agent_message", phase: "final_answer", message: [
      `![Picture](${href(png)})`, `[Guide](${href("guide.md")})`, `[Audio](${href("sample.wav")})`,
      `[Damaged](${href("damaged.png")})`, `[Large](${href("large.png")})`
    ].join(" ") }],
    ["event_msg", { type: "task_complete", turn_id: "media" }]
  ]);
  const requests: string[] = [];
  page.on("request", (request) => {
    const url = new URL(request.url());
    if (url.pathname.endsWith("/editor/download")) requests.push(url.searchParams.get("preview") ?? "download");
  });
  const viewer = page.getByTestId("file-workspace");
  const image = viewer.getByTestId("file-preview-image");
  const close = viewer.getByRole("button", { name: "Close", exact: true });
  const open = (name: string) => page.getByRole("link", { name, exact: true }).click();
  try {
    await page.setViewportSize({ width: 390, height: 844 });
    await page.goto(`${baseURL}/?session=${sessionId}`);
    await expect(page.getByRole("link", { name: "Picture" })).toBeVisible();
    expect(requests).toEqual([]);
    await open("Picture");
    await expect(image).toHaveJSProperty("naturalWidth", 512);
    await expect(viewer.getByTestId("file-edit-mode")).toHaveCount(0);
    await expect.poll(() => image.evaluate((node) => node.clientWidth)).toBeLessThan(390);
    await viewer.getByTestId("file-preview-actual-size").click();
    await expect(image).toHaveJSProperty("clientWidth", 512);
    await viewer.getByTestId("file-preview-fit").click();
    await expect.poll(() => image.evaluate((node) => node.clientWidth)).toBeLessThan(390);
    const downloaded = page.waitForEvent("download");
    await viewer.getByTestId("file-download").click();
    const file = await downloaded;
    expect(file.suggestedFilename()).toBe(png);
    expect(fs.readFileSync(await file.path()).equals(icon)).toBe(true);
    expect(requests).toEqual(["1"]);
    await close.click();
    await open("Audio");
    await expect(viewer.getByTestId("file-preview-audio")).toHaveJSProperty("duration", 0.1);
    await close.click();
    await open("Damaged");
    await expect(viewer.getByTestId("file-preview-error")).toBeVisible();
    await expect(viewer.getByTestId("file-download")).toBeEnabled();
    await close.click();
    await open("Large");
    await expect(viewer.getByTestId("file-preview-error")).toContainText("too large");
    await expect(viewer.getByTestId("file-download")).toBeEnabled();
    await close.click();
    await open("Guide");
    await expect(viewer.locator(".markdown-body")).toContainText("<em>literal</em>");
    await expect(viewer.locator(".markdown-body em")).toHaveCount(0);
    await expect(viewer.locator(".hljs-keyword")).toHaveText("const");
    await expect(viewer.locator("[data-copy-code]")).toBeVisible();
    await viewer.getByTestId("file-edit-mode").click();
    const editor = viewer.locator(".monaco-editor");
    await expect(editor).toBeVisible();
    await editor.locator(".view-lines").click();
    await page.keyboard.press("Control+End");
    await page.keyboard.press("Enter");
    await page.keyboard.insertText("Unsaved notes");
    await expect(viewer.getByTestId("file-save")).toBeEnabled();
    await viewer.getByTestId("file-preview-mode").click();
    await expect(viewer.getByText("Unsaved notes")).toBeVisible();
    await open("Vector");
    await expect(image).toHaveJSProperty("naturalWidth", 1200);
    await viewer.getByTestId("file-source-mode").click();
    await expect(editor).toBeVisible();
    await viewer.getByTestId("file-preview-mode").click();
    await expect(image).toHaveJSProperty("naturalHeight", 500);
    await page.locator(".workspace-tab-strip").getByRole("button", { name: "• guide.md", exact: true }).click();
    await expect(viewer.getByText("Unsaved notes")).toBeVisible();
    expect(fs.readFileSync(path.join(directory, "guide.md"), "utf8")).toBe(guide);
    page.once("dialog", (dialog) => dialog.dismiss());
    await close.click();
    await expect(viewer.getByTestId("file-save")).toBeEnabled();
    await viewer.getByTestId("file-save").click();
    await expect(viewer.getByTestId("file-save")).toHaveCount(0);
    expect(fs.readFileSync(path.join(directory, "guide.md"), "utf8")).toContain("Unsaved notes");
  } finally {
    fs.unlinkSync(rollout);
    fs.rmSync(directory, { recursive: true });
  }
});
