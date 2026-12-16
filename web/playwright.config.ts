import { defineConfig } from "@playwright/test";

const previewPort = Number(process.env.PLAYWRIGHT_PORT ?? "4173");
export default defineConfig({
  testDir: "./tests",
  testIgnore: ["**/live/**", "**/capture/**"],
  // `.test.ts` files under tests/ are Vitest.
  testMatch: "**/*.spec.ts",
  forbidOnly: !!process.env.CI,
  timeout: 30000,
  retries: process.env.CI ? 1 : 0,
  fullyParallel: true,
  workers: process.env.CI ? 6 : undefined,
  use: {
    baseURL: `http://localhost:${previewPort}`,
    headless: true,
    screenshot: "only-on-failure",
    trace: process.env.AOE_DEBUG_RERUN ? "on" : "on-first-retry",
  },
  webServer: {
    command: `npx vite preview --port ${previewPort}`,
    port: previewPort,
    reuseExistingServer: !process.env.CI,
  },
  reporter: process.env.CI
    ? [["html", { open: "never" }], ["github"], ["junit", { outputFile: "test-report.junit.xml" }]]
    : "list",
  projects: [
    {
      name: "chromium",
      use: { browserName: "chromium" },
    },
  ],
});
