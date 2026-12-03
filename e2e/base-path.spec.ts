import fs from "node:fs";
import path from "node:path";

import { expect, test } from "@playwright/test";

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

test("loads historical commands only when their rows are opened", async ({ page, baseURL }, testInfo) => {
  const timestamp = Date.parse("2026-05-03T00:00:00Z").toString(16).padStart(12, "0");
  const sessionId = `${timestamp.slice(0, 8)}-${timestamp.slice(8)}-7${crypto.randomUUID().slice(15)}`;
  const codexHome = testInfo.config.metadata.codexHome as string;
  const directory = path.join(codexHome, "sessions", "2026", "05", "03");
  const rollout = path.join(directory, `rollout-2026-05-03T00-00-00-${sessionId}.jsonl`);
  const prompt = "Inspect the historical request";
  const final = "Finished checking the historical request";
  const progress = "Checking the recorded command";
  const command = "echo history-marker";
  const output = "recorded command output";
  const records = [
    ["session_meta", { id: sessionId, cwd: process.cwd(), timestamp: "2026-05-03T00:00:00Z" }],
    ["event_msg", { type: "task_started", turn_id: "history-turn" }],
    ["event_msg", { type: "user_message", message: prompt }],
    ["event_msg", { type: "agent_message", phase: "commentary", message: progress }],
    ["response_item", { type: "function_call", name: "exec_command", call_id: "history-call", arguments: JSON.stringify({ cmd: command }) }],
    ["response_item", { type: "function_call_output", call_id: "history-call", output }],
    ["response_item", { type: "message", role: "assistant", phase: "final_answer", content: [{ type: "output_text", text: final }] }],
    ["event_msg", { type: "task_complete", turn_id: "history-turn" }]
  ];
  fs.mkdirSync(directory, { recursive: true });
  fs.writeFileSync(rollout, records.map(([type, payload], i) =>
    JSON.stringify({ timestamp: `2026-05-03T00:00:0${i}Z`, type, payload })
  ).join("\n") + "\n");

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
    await page.goto("/");
    await page.getByTestId("login-password").fill(process.env.CODEX_WEBUI_E2E_PASSWORD ?? "test");
    await page.getByTestId("login-submit").click();
    await expect(page.getByTestId("workspace-shell")).toBeVisible();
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
