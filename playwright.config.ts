import { defineConfig } from "@playwright/test";
import path from "node:path";

const port = Number(process.env.CODEX_WEBUI_E2E_PORT ?? 44173);
const basePath = process.env.CODEX_WEBUI_E2E_BASE_PATH ?? "/e2e/base";
const password = process.env.CODEX_WEBUI_E2E_PASSWORD ?? "test";
const baseURL = `http://127.0.0.1:${port}${basePath}`;
const runtimeDir = path.resolve(".data", "e2e", String(port));
const codexHome = path.join(runtimeDir, "codex-home");
const fakeCodexBin =
  process.env.CODEX_WEBUI_E2E_FAKE_CODEX_BIN ??
  path.join(process.cwd(), "backend", "target", "debug", `fake_codex_app_server${process.platform === "win32" ? ".exe" : ""}`);

export default defineConfig({
  testDir: "e2e",
  metadata: { codexHome },
  fullyParallel: false,
  retries: 0,
  timeout: 90_000,
  expect: {
    timeout: 15_000
  },
  use: {
    baseURL,
    browserName: "chromium",
    trace: "retain-on-failure"
  },
  webServer: {
    command: "cargo run --manifest-path backend/Cargo.toml",
    cwd: ".",
    timeout: 180_000,
    reuseExistingServer: false,
    url: `${baseURL}/`,
    env: {
      ...process.env,
      HOST: "127.0.0.1",
      CODEX_HOME: codexHome,
      CODEX_WEBUI_DATA_DIR: path.join(runtimeDir, "data"),
      CODEX_WEBUI_PROFILES_JSON: "[]",
      PORT: String(port),
      CODEX_WEBUI_BASE_PATH: basePath,
      CODEX_WEBUI_ALLOWED_ROOTS: process.cwd(),
      CODEX_WEBUI_CODEX_BIN: fakeCodexBin,
      CODEX_WEBUI_MAX_APP_SERVERS: "1",
      CODEX_WEBUI_PASSWORD: password,
      CODEX_WEBUI_SESSION_SECRET: "codex-webui-e2e-session-secret-000000",
      CODEX_WEBUI_SERVER_THREADS: "1",
      CODEX_WEBUI_BLOCKING_THREADS: "4",
      CODEX_WEBUI_SERVER_THREAD_STACK_BYTES: "2097152",
      RUST_LOG: process.env.RUST_LOG ?? "warn"
    }
  }
});
