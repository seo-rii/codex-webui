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

  test("details reveal Mermaid diagrams with copyable source and a fallback for invalid syntax", async ({ page, baseURL }, testInfo) => {
    // Keep all three diagrams in view when the chat follows the growing reply.
    await page.setViewportSize({ width: 1280, height: 1300 });
    const source = "flowchart LR\n  A[Start] --> B[Done]";
    const message = [
      "<details><summary>**Plan**</summary>",
      "",
      "- Check the result",
      "",
      "~~~mermaid", source, "~~~",
      "~~~mermaid", "invalid syntax", "~~~",
      "~~~mermaid", "sequenceDiagram\n  A->>B: Hello", "~~~",
      "</details>"
    ].join("\n");
    const { sessionId, rollout } = writeSession(testInfo.config.metadata.codexHome, [
      ["event_msg", { type: "task_started", turn_id: "diagrams" }],
      ["event_msg", { type: "user_message", message: "Show the plan" }],
      ["event_msg", { type: "agent_message", phase: "final_answer", message }],
      ["event_msg", { type: "task_complete", turn_id: "diagrams", last_agent_message: message }]
    ]);
    try {
      await login(page);
      await page.goto(`${baseURL}/?session=${sessionId}`);
      const details = page.locator('[data-turn-id="diagrams"] .final-reply details');
      const summary = details.locator("summary");
      await expect(summary.locator("strong")).toHaveText("Plan");
      await expect(details.locator("li")).toBeHidden();
      await expect(details.locator(".mermaid-preview")).toHaveCount(0);
      await summary.click();
      await expect(details.locator("li")).toBeVisible();
      const diagrams = details.locator(".mermaid-block");
      const first = diagrams.first();
      const preview = first.locator(".mermaid-preview img");
      await expect(preview).toBeVisible();
      await expect.poll(() => preview.evaluate((image: HTMLImageElement) => image.naturalWidth)).toBeGreaterThan(0);
      await expect(first.locator("pre")).toBeHidden();
      await expect(diagrams.last().locator(".mermaid-preview img")).toBeVisible();
      await expect(diagrams.nth(1).locator("pre")).toHaveText("invalid syntax");
      await expect(diagrams.nth(1).locator("pre")).toBeVisible();
      const copied = await page.evaluateHandle(() => {
        let text = "";
        Object.defineProperty(navigator, "clipboard", {
          value: { writeText: async (value: string) => { text = value; } }
        });
        return () => text;
      });
      await first.locator("[data-copy-code]").click();
      await expect.poll(() => copied.evaluate((read) => read())).toBe(source);
      await first.locator(".mermaid-toggle").click();
      await expect(first.locator("pre code")).toHaveText(source);
      await expect(preview).toBeHidden();
      await first.locator(".mermaid-toggle").click();
      await expect(preview).toBeVisible();
      await summary.click();
      await expect(preview).toBeHidden();
    } finally {
      fs.unlinkSync(rollout);
    }
  });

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

    const preferenceReads = await page.evaluateHandle(() => {
      let count = 0;
      const get = Storage.prototype.getItem;
      Storage.prototype.getItem = function (key) {
        if (key === "codex-webui.composer.send-on-enter") count++;
        return get.call(this, key);
      };
      return () => { Storage.prototype.getItem = get; return count; };
    });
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
    expect(await preferenceReads.evaluate(count => count())).toBe(0);

    const draft = "Keep my next question";
    await page.locator(".composer-textarea").fill(draft);
    for (let step = 0; step < 6; step++) {
      delta(" more");
      await page.clock.runFor(60);
    }
    await expect.poll(() => saves).toEqual([draft]);
    delta(" still writing");
    await page.clock.runFor(400);

    delta("\n\n[late][doc]\n\n~~~js\nconst n = 42;\n~~~\n\nTail");
    await page.clock.runFor(32);
    await expect(reply.locator("pre")).toContainText("const n = 42;");
    const firstParagraph = await reply.locator("p").first().elementHandle();
    const codeBlock = await reply.locator("pre").elementHandle();
    delta(" update");
    await page.clock.runFor(32);
    await expect(reply).toContainText("Tail update");
    expect(await firstParagraph!.evaluate(node => node.isConnected)).toBe(true);
    expect(await codeBlock!.evaluate(node => node.isConnected)).toBe(true);
    delta("\n\n[doc]: ./README.md");
    await page.clock.runFor(32);
    await expect(reply.getByRole("link", { name: "late" })).toHaveAttribute("href", "./README.md");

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
    await viewer.getByTestId("file-edit-mode").click();
    await editor.locator(".view-lines").click();
    await page.keyboard.press("Control+End");
    for (const char of "abc") await page.keyboard.press(char);
    await expect(editor.locator(".view-lines")).toContainText("</svg>abc");
    await page.keyboard.press("Control+z");
    await expect(editor.locator(".view-lines")).not.toContainText("abc");
    await expect(viewer.getByTestId("file-save")).toBeDisabled();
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

test("nonblocking questions stay actionable alongside streaming and leave the composer intact", async ({ page, baseURL }, testInfo) => {
  await login(page);
  const { sessionId, rollout } = writeSession(testInfo.config.metadata.codexHome, [
    ["event_msg", { type: "task_started", turn_id: "previous" }],
    ["event_msg", { type: "user_message", message: "Start from a real session" }],
    ["event_msg", { type: "task_complete", turn_id: "previous", last_agent_message: "Previous reply" }]
  ]);
  const turnId = "asking";
  const questions = [
    { title: "Which palette?", options: ["Ocean", "Forest"] },
    { title: "Any other requirements?", options: null },
    { title: "Optional comments?", options: null }
  ];
  const questionItem = {
    id: "ask-01", type: "agentMessage", phase: "final_answer", delivery: "async", questions,
    text: "Which palette?\n- Ocean\n- Forest\n\nAny other requirements?\n\nOptional comments?"
  };
  const sends: { method: string; params: Record<string, unknown> }[] = [];
  let client: WebSocketRoute;
  let live = false;
  await page.routeWebSocket(/\/ws(?:\?|$)/u, (socket) => {
    const server = socket.connectToServer();
    socket.onMessage((message) => {
      const request = JSON.parse(String(message));
      if (request.params?.sessionId === sessionId) {
        if (request.method === "session/subscribe") client = socket;
        if (live && ["session/get", "session/latestCompletedTurn/get"].includes(request.method)) return;
        if (live && ["turn/steer", "turn/start", "turn/abort", "approval/resolve", "session/draft/clear"].includes(request.method)) {
          sends.push(request);
          socket.send(JSON.stringify({ kind: "response", id: request.id, ok: true, result: { ok: true, turnId } }));
          return;
        }
      }
      server.send(message);
    });
  });
  const emit = (event: object) => client.send(JSON.stringify({ kind: "event", sessionId, event }));
  const notify = (method: string, params: object) => emit({ kind: "notification", method, params });
  const ask = (id: string, isBlocking: boolean) => emit({
    kind: "serverRequest", method: "item/tool/requestUserInput", id, params: {
      threadId: sessionId, turnId, itemId: "rpc-" + id, isBlocking, autoResolutionMs: 0,
      questions: [
        { id: "color", header: "Contrast", question: "Contrast " + id, options: [{ label: "High", description: "Easier to read" }] },
        { id: "extra", question: "Extra " + id, isSecret: true }
      ]
    }
  });
  try {
    await page.clock.install();
    await page.goto(baseURL + "/?session=" + sessionId);
    await expect(page.locator('[data-turn-id="previous"] .final-reply')).toContainText("Previous reply");
    await expect.poll(() => Boolean(client)).toBe(true);
    await page.clock.pauseAt(new Date(Date.now() + 5_000));
    await page.clock.runFor(100);
    live = true;
    const draft = "My separate follow-up";
    await page.locator(".composer-textarea").fill(draft);
    notify("turn/started", { turn: { id: turnId, status: "inProgress", items: [] } });
    notify("item/completed", { turnId, item: { ...questionItem, id: turnId + ":agent:145" } });
    const turn = page.locator('[data-turn-id="asking"]');
    const cards = page.getByTestId("user-questions");
    const palette = cards.filter({ hasText: "Which palette?" });
    const extra = cards.filter({ hasText: "Any other requirements?" });
    const optional = cards.filter({ hasText: "Optional comments?" });
    await page.clock.runFor(48);
    await expect(cards).toHaveCount(3);
    await expect(palette.getByRole("button", { name: "Ocean" })).toHaveAttribute("aria-pressed", "true");
    await extra.getByRole("textbox").fill("Use larger type");
    notify("item/completed", { turnId, item: { id: "update", type: "agentMessage", phase: "final_answer",
      delivery: "async", text: "Still checking the layout" } });
    await page.clock.runFor(48);
    await expect(turn.getByTestId("async-message")).toContainText("Still checking the layout");
    await expect(turn.getByTestId("final-reply")).toHaveCount(0);
    await expect(turn.locator(".work-toggle")).toHaveCount(0);
    await expect(extra.getByRole("textbox")).toHaveValue("Use larger type");
    await optional.getByRole("button", { name: "Skip" }).click();
    await expect(optional).toContainText("Skipped");
    // An event-only replay can reach us before the native ID. The blank
    // start and authoritative completion must preserve focus and drafts.
    await extra.getByRole("textbox").focus();
    notify("item/started", { turnId, item: { ...questionItem, text: "", questions: null } });
    notify("item/completed", { turnId, item: questionItem });
    await page.clock.runFor(32);
    await expect(cards).toHaveCount(3);
    await expect(extra.getByRole("textbox")).toHaveValue("Use larger type");
    await expect(extra.getByRole("textbox")).toBeFocused();
    await expect(optional).toContainText("Skipped");
    expect(sends).toHaveLength(0);
    await palette.getByRole("button", { name: "Forest" }).click();
    await palette.getByRole("button", { name: "Send answer" }).click();
    await expect(palette).toContainText("Answered");
    await extra.getByRole("button", { name: "Send answer" }).click();
    await expect(extra).toContainText("Answered");
    expect(sends).toHaveLength(2);
    for (const [index, answer] of ["Forest", "Use larger type"].entries()) {
      const prompt = "<send_user_message_question_reply>\n" + JSON.stringify([{
        questionItemId: JSON.stringify(["request_user_input_async", questionItem.id, index]),
        question: questions[index].title, answer
      }]) + "\n</send_user_message_question_reply>";
      expect(sends[index]).toMatchObject({ method: "turn/steer", params: {
        sessionId, activeTurnId: turnId, prompt, attachmentIds: [], skills: []
      }});
      notify("item/completed", { turnId, item: { type: "userMessage", id: "answer-" + index, text: prompt } });
    }
    await expect(turn.locator(".user-bubble")).toHaveCount(2);
    await expect(turn.locator(".user-bubble").first()).toContainText("Forest");
    await expect(turn).not.toContainText("send_user_message_question_reply");
    await expect(page.locator(".composer-textarea")).toHaveValue(draft);

    ask("42", false);
    ask("43", true);
    const rpc = cards.filter({ hasText: "Contrast 42" });
    const blocking = cards.filter({ hasText: "Contrast 43" });
    await expect(rpc).toBeVisible();
    await expect(blocking).toContainText("Input Required");
    await expect(blocking.getByRole("button", { name: "Skip" })).toHaveCount(0);
    await rpc.getByRole("button", { name: /High/ }).click();
    await rpc.locator('input[type="password"]').fill("fixture");
    await expect(blocking.locator('input[type="password"]')).toHaveValue("");
    await rpc.getByRole("button", { name: "Send answer" }).click();
    await expect(rpc).toHaveCount(0);
    expect(sends[2]).toMatchObject({ method: "approval/resolve", params: {
      sessionId, requestId: "42", result: { answers: { color: { answers: ["High"] }, extra: { answers: ["fixture"] } } }
    }});
    notify("serverRequest/resolved", { requestId: 43 });
    await expect(blocking).toHaveCount(0);
    ask("44", false);
    await cards.filter({ hasText: "Contrast 44" }).getByRole("button", { name: "Skip" }).click();
    await expect(cards).toHaveCount(3);
    expect(sends[3]).toMatchObject({ method: "approval/resolve", params: {
      requestId: "44", result: { answers: {} }
    }});
    // A reply from another client should close only its own question. The
    // other question stays editable until the originating turn finishes.
    await page.setViewportSize({ width: 390, height: 844 });
    const followUp = { ...questionItem, id: "more", questions: [
      { title: "Approval from your team?" },
      { title: "Any remaining notes?", options: ["a".repeat(160)] }
    ] };
    notify("item/completed", { turnId, item: followUp });
    const remote = cards.filter({ hasText: "Approval from your team?" });
    const notes = cards.filter({ hasText: "Any remaining notes?" });
    await page.clock.runFor(32);
    await expect(remote.getByRole("textbox")).toBeEditable();
    notify("item/completed", { turnId, item: { id: "remote-answer", type: "userMessage", text:
      "<send_user_message_question_reply>" + JSON.stringify({
        questionItemId: JSON.stringify(["request_user_input_async", "more", 0]),
        question: followUp.questions[0].title, answer: "Yes"
      }) + "</send_user_message_question_reply>"
    }});
    await expect(remote.getByRole("button")).toHaveCount(0);
    await expect(remote).toContainText("Answered");
    await expect(notes.getByRole("textbox")).toBeEditable();
    expect(await notes.evaluate(el => el.scrollWidth <= el.clientWidth && el.getBoundingClientRect().right <= window.innerWidth)).toBe(true);
    const final = { id: "done", type: "agentMessage", phase: "final_answer", text: "Final design is ready" };
    notify("turn/completed", { turn: { id: turnId, status: "completed", items: [final] } });
    await expect(turn.getByTestId("final-reply").locator(".markdown-body")).toHaveText(final.text);
    await expect(turn.getByTestId("user-questions").getByRole("button")).toHaveCount(0);
    await expect(page.locator(".composer-textarea")).toHaveValue(draft);
    expect(sends).toHaveLength(4);
  } finally {
    fs.unlinkSync(rollout);
  }
});

test("restored questions pair with their replies and never replace the final message", async ({ page, baseURL }, testInfo) => {
  const turnId = "answered";
  const questions = [{ title: "Choose a size", options: ["Small", "Large"] }];
  const answer = "<send_user_message_question_reply>\n" + JSON.stringify([{
    questionItemId: JSON.stringify(["request_user_input_async", "ask-id", 0]),
    question: questions[0].title, answer: "Large"
  }]) + "\n</send_user_message_question_reply>";
  const { sessionId, rollout } = writeSession(testInfo.config.metadata.codexHome, [
    ["event_msg", { type: "task_started", turn_id: turnId }],
    ["event_msg", { type: "user_message", message: "Make a diagram" }],
    ["response_item", { type: "function_call", name: "request_user_input_async", namespace: "message_user",
      call_id: "ask-id", arguments: JSON.stringify({ questions }) }],
    ["event_msg", { type: "agent_message", message: "Choose a size\n- Small\n- Large",
      phase: "final_answer", delivery: "async", questions }],
    ["event_msg", { type: "user_message", message: answer }],
    ["event_msg", { type: "agent_message", message: "Rendering the diagram", phase: "final_answer", delivery: "async" }],
    ["event_msg", { type: "agent_message", message: "Diagram complete", phase: "final_answer" }],
    ["event_msg", { type: "task_complete", turn_id: turnId, last_agent_message: "Diagram complete" }]
  ]);
  try {
    await login(page);
    await page.goto(baseURL + "/?session=" + sessionId);
    const turn = page.locator('[data-turn-id="answered"]');
    for (let attempt = 0; attempt < 2; attempt++) {
      if (attempt) await page.reload();
      await expect(turn.getByTestId("final-reply").locator(".markdown-body")).toHaveText("Diagram complete");
      const card = turn.getByTestId("user-questions");
      await expect(card).toHaveCount(1);
      await expect(card).toContainText("Choose a size");
      await expect(card).toContainText("Answered");
      await expect(card.getByRole("button")).toHaveCount(0);
      await expect(turn.locator(".user-bubble").last()).toContainText("Large");
      await expect(turn.getByTestId("async-message")).toHaveText(/Rendering the diagram/);
      await expect(turn).not.toContainText("send_user_message_question_reply");
    }
  } finally {
    fs.unlinkSync(rollout);
  }
});

test("session updates remove misclassified children and preserve ordinary untitled threads", async ({ page, baseURL }, testInfo) => {
  await login(page);
  const { sessionId, rollout } = writeSession(testInfo.config.metadata.codexHome, [
    ["event_msg", { type: "task_started", turn_id: "root" }],
    ["event_msg", { type: "user_message", message: "Root workspace" }],
    ["event_msg", { type: "task_complete", turn_id: "root", last_agent_message: "Ready" }]
  ]);
  let client: WebSocketRoute;
  await page.routeWebSocket(/\/ws(?:\?|$)/u, (socket) => {
    const server = socket.connectToServer();
    socket.onMessage((message) => {
      const request = JSON.parse(String(message));
      if (request.method === "session/subscribe" && request.params.sessionId === sessionId) client = socket;
      server.send(message);
    });
  });
  const update = (id: string, extra: object = {}) => client.send(JSON.stringify({
    kind: "globalEvent",
    event: { kind: "notification", method: "codex-webui/sessionSummaryUpdated", params: {
      profileId: "default",
      session: {
        id, name: "New session", preview: "", isSubagent: false, status: "running", archived: false,
        cwd: process.cwd(), createdAt: Date.now(), updatedAt: Date.now(), tags: [], pinned: false, ...extra
      }
    }}
  }));
  try {
    await page.goto(baseURL + "/?session=" + sessionId);
    await expect(page.locator('[data-turn-id="root"] .final-reply')).toContainText("Ready");
    await expect.poll(() => Boolean(client)).toBe(true);
    const child = page.locator('[data-session-id="worker-a"]');
    const normal = page.locator('[data-session-id="normal"]');
    update("worker-a", { preview: "Temporary row" });
    await expect(child).toContainText("Temporary row");
    update("worker-a", { parentThreadId: sessionId });
    await expect(child).toHaveCount(0);
    update("worker-a", { preview: "Late stale update" });
    update("worker-b", { source: { subAgent: "review" } });
    update("normal", { forkedFromId: sessionId, sessionId, preview: "Review the report. More detail" });
    await expect(normal).toContainText("Review the report");
    await expect(normal).not.toContainText("New session");
    await expect(child).toHaveCount(0);
    await expect(page.locator('[data-session-id="worker-b"]')).toHaveCount(0);
    update("normal", { name: "My chosen name" });
    await expect(normal).toContainText("My chosen name");
  } finally {
    fs.unlinkSync(rollout);
  }
});

test("delayed session reads cannot reopen answered questions or discard newer ones", async ({ page, baseURL }, testInfo) => {
  await login(page);
  const { sessionId, rollout } = writeSession(testInfo.config.metadata.codexHome, [
    ["event_msg", { type: "task_started", turn_id: "history" }],
    ["event_msg", { type: "user_message", message: "Begin" }],
    ["event_msg", { type: "task_complete", turn_id: "history", last_agent_message: "First task completed" }]
  ]);
  const turn = { id: "questions", status: "inProgress", startedAt: Date.now(), items: [] };
  const question = (id: string) => ({
    kind: "serverRequest", method: "item/tool/requestUserInput", id, createdAt: new Date().toISOString(),
    params: { threadId: sessionId, turnId: turn.id, itemId: id, isBlocking: false,
      questions: [{ id: "choice", question: "Request " + id }] }
  });
  let client: WebSocketRoute;
  let initial: Record<string, unknown>;
  let delayed: string | undefined;
  let hold = false;
  const answers: unknown[] = [];
  const emit = (event: object, sequence: number) => client.send(JSON.stringify({
    kind: "event", sessionId, event: { ...event, streamEpoch: "new-connection", streamSequence: sequence }
  }));
  await page.addInitScript(() => { Object.defineProperty(window, "DecompressionStream", { value: undefined }); });
  await page.routeWebSocket(/\/ws(?:\?|$)/u, (socket) => {
    const server = socket.connectToServer();
    let firstRead: string;
    socket.onMessage(message => {
      const request = JSON.parse(String(message));
      if (request.params?.sessionId === sessionId) {
        client = socket;
        if (request.method === "session/get") {
          if (hold) {
            delayed ??= request.id;
            return;
          }
          firstRead = request.id;
        }
        if (request.method === "approval/resolve") {
          answers.push(request.params.result);
          socket.send(JSON.stringify({ kind: "response", id: request.id, ...(answers.length === 1
            ? { ok: false, error: "Please retry" } : { ok: true, result: { ok: true } }) }));
          return;
        }
      }
      server.send(message);
    });
    server.onMessage(message => {
      const response = JSON.parse(String(message));
      if (firstRead && response.id === firstRead && response.result?.thread) initial = response.result;
      socket.send(message);
    });
  });
  try {
    await page.goto(baseURL + "/?session=" + sessionId);
    await expect(page.locator('[data-turn-id="history"] .final-reply')).toContainText("First task completed");
    await expect.poll(() => Boolean(initial)).toBe(true);
    hold = true;
    emit({ kind: "notification", method: "turn/started", params: { turn } }, 1);
    emit({ kind: "notification", method: "item/completed", params: {
      turnId: turn.id, item: {
        id: "async", type: "agentMessage", delivery: "async", phase: "final_answer",
        text: "Live question", questions: [{ title: "Live question" }]
      }
    } }, 2);
    const cards = page.getByTestId("user-questions");
    const live = cards.filter({ hasText: "Live question" }).getByRole("textbox");
    await live.fill("Keep this too");
    // No event lands during the read. The server already knows the active ID
    // but the rollout still contains only the previous, completed turn.
    emit({ kind: "notification", method: "thread/tokenUsage/updated", params: {} }, 4);
    await expect.poll(() => delayed).toBeTruthy();
    client!.send(JSON.stringify({ kind: "response", id: delayed, ok: true, result: {
      ...initial!, streamEpoch: "new-connection", streamSequence: 4, activeTurnId: turn.id,
      thread: { ...(initial!.thread as object), status: "running" },
      pendingRequests: [question("recovered")]
    }}));
    await expect(cards.filter({ hasText: "Request recovered" })).toBeVisible();
    await expect(live).toHaveValue("Keep this too");
    delayed = undefined;
    emit({ kind: "notification", method: "thread/tokenUsage/updated", params: {} }, 6);
    await expect.poll(() => delayed).toBeTruthy();
    emit(question("older"), 7);
    emit(question("new"), 8);
    emit({ kind: "notification", method: "serverRequest/resolved", params: { requestId: "older" } }, 9);
    const newer = cards.filter({ hasText: "Request new" });
    // A second gap schedules another refresh that shares the outstanding
    // session/get. It must not apply the same stale request list twice.
    emit({ kind: "notification", method: "thread/tokenUsage/updated", params: {} }, 11);
    await newer.getByRole("textbox").fill("Keep this response");
    await page.evaluate(() => new Promise<void>(resolve => requestAnimationFrame(() => setTimeout(resolve, 0))));
    client!.send(JSON.stringify({ kind: "response", id: delayed, ok: true, result: {
      ...initial!, streamEpoch: "new-connection", streamSequence: 6, activeTurnId: turn.id,
      thread: { ...(initial!.thread as object), status: "running", turns: [turn] },
      pendingRequests: [question("older"), question("other")]
    }}));
    await expect(cards.filter({ hasText: "Request other" })).toBeVisible();
    await expect(live).toHaveValue("Keep this too");
    await expect(cards.filter({ hasText: "Request older" })).toHaveCount(0);
    await expect(newer.getByRole("textbox")).toHaveValue("Keep this response");
    const submit = newer.getByRole("button", { name: "Send answer" });
    await submit.click();
    await expect.poll(() => answers.length).toBe(1);
    await expect(submit).toBeEnabled();
    await expect(newer.getByRole("textbox")).toHaveValue("Keep this response");
    await submit.click();
    await expect(newer).toHaveCount(0);
    expect(answers).toEqual(Array(2).fill({ answers: { choice: { answers: ["Keep this response"] } } }));
  } finally {
    fs.unlinkSync(rollout);
  }
});

test("sidebar keeps the selected profile and visible row when another profile has the same session ID", async ({ page, baseURL }, testInfo) => {
  await login(page);
  const { sessionId, rollout } = writeSession(testInfo.config.metadata.codexHome, [
    ["event_msg", { type: "task_started", turn_id: "sidebar" }],
    ["event_msg", { type: "user_message", message: "Primary session" }],
    ["event_msg", { type: "task_complete", turn_id: "sidebar", last_agent_message: "Ready" }]
  ]);
  let client: WebSocketRoute;
  const profiles: string[] = [];
  let primary: Record<string, unknown>;
  await page.addInitScript(() => { Object.defineProperty(window, "DecompressionStream", { value: undefined }); });
  await page.routeWebSocket(/\/ws(?:\?|$)/u, (socket) => {
    const server = socket.connectToServer();
    socket.onMessage((message) => {
      const request = JSON.parse(String(message));
      if (request.method === "session/subscribe" && request.params.sessionId === sessionId) client = socket;
      if (request.method === "session/get" && request.params.sessionId === sessionId && request.params.profileId === "other") {
        socket.send(JSON.stringify({ kind: "response", id: request.id, ok: true, result: {
          ...primary, profileId: "other", activeTurnId: "copy",
          thread: { ...(primary.thread as object), name: "Other copy", status: "running", turns: [
            { id: "copy", status: "inProgress", items: [
              { type: "agentMessage", id: "copy-reply", phase: "final_answer", text: "Other profile only" }
            ] }
          ] }
        }}));
        return;
      }
      if (request.method === "session/organization/update" && request.params.sessionId === sessionId) {
        profiles.push(request.params.profileId);
        socket.send(JSON.stringify({ id: request.id, kind: "response", ok: true,
          result: { meta: { pinned: true, tags: [] }, knownTags: [], sessionFolders: [] } }));
        return;
      }
      server.send(message);
    });
    server.onMessage(message => {
      const response = JSON.parse(String(message));
      if (response.result?.thread?.id === sessionId && response.result.cacheVersion) primary = response.result;
      socket.send(message);
    });
  });
  const now = Date.now();
  const update = (id: string, index: number, extra: object = {}) => client.send(JSON.stringify({
    kind: "globalEvent", event: { kind: "notification", method: "codex-webui/sessionSummaryUpdated", params: {
      profileId: "other",
      session: {
        id, name: "Other copy", preview: "", status: "completed", archived: false,
        cwd: process.cwd(), createdAt: now, updatedAt: now - index, tags: [], pinned: false, ...extra
      }
    }}
  }));
  try {
    await page.clock.install();
    await page.goto(baseURL + "/?session=" + sessionId);
    await expect(page.locator('[data-turn-id="sidebar"] .final-reply')).toContainText("Ready");
    await expect.poll(() => Boolean(client)).toBe(true);
    for (let i = 0; i < 46; i++) update("sidebar-" + i, i, { name: "Row " + i });
    update(sessionId, 18, { highlight: { kind: "attention", reason: "failed", at: now } });
    const copies = page.locator('[data-session-id="' + sessionId + '"]');
    await expect(copies).toHaveCount(2);
    const other = copies.filter({ hasText: "Other copy" });
    await expect(copies.locator('[aria-current="true"]')).toHaveCount(1);
    await expect(other.locator('[aria-current="true"]')).toHaveCount(0);
    await expect(other.locator(".session-attention-pill--failed")).toHaveCount(1);
    await expect(copies.locator(".session-attention-pill--failed")).toHaveCount(1);
    const row = page.locator('[data-session-id="sidebar-30"]');
    await row.evaluate((el) => {
      const list = el.parentElement!;
      list.style.overflowAnchor = "none";
      list.scrollTop += el.getBoundingClientRect().top - list.getBoundingClientRect().top - 4;
    });
    const offset = () => row.evaluate(el => el.getBoundingClientRect().top - el.parentElement!.getBoundingClientRect().top);
    const before = await offset();
    update("sidebar-new", -1, { name: "Top" });
    await expect(page.locator('[data-session-id="sidebar-new"]')).toHaveCount(1);
    await expect.poll(async () => Math.abs(await offset() - before)).toBeLessThan(2);
    await other.hover();
    await other.getByRole("button", { name: /pin thread/i }).click();
    await expect.poll(() => profiles).toEqual(["other"]);
    // A delayed save from the first profile must not copy the second
    // profile's conversation into the first one's IndexedDB entry.
    await expect.poll(() => Boolean(primary)).toBe(true);
    await page.clock.pauseAt(new Date(Date.now() + 5_000));
    client!.send(JSON.stringify({ kind: "event", sessionId, event: {
      kind: "notification", method: "turn/started", params: { turn: {
        id: "original", status: "inProgress", items: [
          { type: "agentMessage", id: "active", phase: "final_answer", text: "Original only" }
        ]
      } }
    }}));
    await page.clock.runFor(40);
    await expect(page.locator('[data-turn-id="original"]')).toContainText("Original only");
    await other.locator(".session-row").evaluate(button => (button as HTMLElement).click());
    await page.clock.runFor(100);
    await expect(page.locator('[data-turn-id="copy"]')).toContainText("Other profile only");
    await page.clock.fastForward(3_000);
    const cacheProfiles = () => page.evaluate(async id => {
      type Entry = { key: string; payload: { profileId: string; thread: { id: string } } };
      const rows = await new Promise<Entry[]>((resolve, reject) => {
        const open = indexedDB.open("codex-webui-browser-cache");
        open.onerror = () => reject(open.error);
        open.onsuccess = () => {
          const read = open.result.transaction("session-details").objectStore("session-details").getAll();
          read.onsuccess = () => resolve(read.result);
          read.onerror = () => reject(read.error);
          open.result.close();
        };
      });
      return rows.filter(row => row.payload.thread.id === id)
        .map(row => [JSON.parse(row.key).profileId, row.payload.profileId]).sort();
    }, sessionId);
    await expect.poll(cacheProfiles).toEqual([["default", "default"], ["other", "other"]]);
  } finally {
    fs.unlinkSync(rollout);
  }
});

test("a slow session read cannot erase a saved draft or drop edits on a quick round trip", async ({ page, baseURL }, testInfo) => {
  await login(page);
  const fixtures = ["one", "two"].map(name => writeSession(testInfo.config.metadata.codexHome, [
    ["event_msg", { type: "task_started", turn_id: name }],
    ["event_msg", { type: "user_message", message: "Question " + name }],
    ["event_msg", { type: "task_complete", turn_id: name, last_agent_message: "Result " + name }]
  ]));
  const [first, second] = fixtures.map(entry => entry.sessionId);
  const stored = new Map([[first, "Already on disk"], [second, "Other draft"]]);
  const writes: [string, string][] = [];
  const reads: string[] = [];
  let releaseDetail: (() => void) | undefined;
  let releaseSave: (() => void) | undefined;
  let client: WebSocketRoute;
  let holdDetail = true;
  await page.routeWebSocket(/\/ws(?:\?|$)/u, socket => {
    const server = socket.connectToServer();
    socket.onMessage(message => {
      const { method, params, id } = JSON.parse(String(message));
      const sessionId = params?.sessionId;
      if (holdDetail && method === "session/get" && sessionId === first) {
        holdDetail = false;
        client = socket;
        releaseDetail = () => server.send(message);
        return;
      }
      if (stored.has(sessionId) && method?.startsWith("session/draft/")) {
        const respond = () => socket.send(JSON.stringify({ kind: "response", id, ok: true, result: {
          sessionId, draft: stored.get(sessionId), intent: "message", updatedAt: 1
        }}));
        if (method === "session/draft/get") {
          reads.push(sessionId);
        } else {
          const text = params.draft ?? "";
          writes.push([sessionId, text]);
          if (text === "Leaving immediately") {
            releaseSave = () => { stored.set(sessionId, text); respond(); };
            return;
          }
          stored.set(sessionId, text);
        }
        respond();
        return;
      }
      server.send(message);
    });
  });
  const select = async (id: string) => {
    const button = page.locator('[data-session-id="' + id + '"] .session-row');
    await expect(button).toHaveCount(1);
    await button.evaluate(element => (element as HTMLElement).click());
    await page.clock.runFor(100);
  };
  const input = page.locator(".composer-textarea");
  try {
    await page.clock.install();
    await page.goto(baseURL + "/?session=" + first);
    await expect.poll(() => Boolean(releaseDetail)).toBe(true);
    await page.clock.pauseAt(new Date(Date.now() + 5_000));
    await page.clock.runFor(500);
    expect(writes).toEqual([]);
    expect(reads).toContain(first);
    releaseDetail!();
    await expect(input).toHaveValue("Already on disk");
    await page.clock.runFor(500);
    expect(writes).toEqual([]);
    // The fake runtime lists opened threads only. Announce the second
    // rollout just as an external client opening it would.
    client!.send(JSON.stringify({ kind: "globalEvent", event: {
      kind: "notification", method: "codex-webui/sessionSummaryUpdated", params: {
        profileId: "default", session: { id: second, name: "Result two", preview: "", status: "completed",
          cwd: process.cwd(), createdAt: Date.now(), updatedAt: Date.now(), archived: false, tags: [], pinned: false }
      }
    }}));
    await input.fill("Leaving immediately");
    await select(second);
    await expect(input).toHaveValue("Other draft");
    await expect.poll(() => Boolean(releaseSave)).toBe(true);
    await select(first);
    releaseSave!();
    await expect(input).toHaveValue("Leaving immediately");
    await page.clock.runFor(500);
    expect(writes).toEqual([[first, "Leaving immediately"]]);
    await input.fill("");
    await page.clock.runFor(500);
    await expect.poll(() => writes).toEqual([[first, "Leaving immediately"], [first, ""]]);
  } finally {
    for (const { rollout } of fixtures) fs.unlinkSync(rollout);
  }
});
