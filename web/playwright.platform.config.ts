import { existsSync } from "node:fs";
import { defineConfig, devices } from "@playwright/test";
import liveConfig from "./playwright.live.config";

if (!process.env.AOE_E2E_BINARY || !existsSync(process.env.AOE_E2E_BINARY)) {
  throw new Error("Set AOE_E2E_BINARY to a debug aoe binary built with --features web.");
}

export default defineConfig({
  ...liveConfig,
  testDir: "./tests/platform",
  fullyParallel: false,
  workers: 1,
  reporter: process.env.CI
    ? [
        ["html", { open: "never", outputFolder: "playwright-platform-report" }],
        ["github"],
        ["junit", { outputFile: "test-report.junit.xml" }],
      ]
    : "list",
  projects: [
    {
      name: "webkit-iphone13",
      use: { ...devices["iPhone 13"], browserName: "webkit" },
    },
  ],
});
