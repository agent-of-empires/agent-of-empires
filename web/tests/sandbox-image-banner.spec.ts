import { test, expect } from "./helpers/mockedTest";
import { mockStaticApis } from "./helpers/apiMocks";
import type { Page } from "@playwright/test";

const IMAGE = "ghcr.io/agent-of-empires/aoe-sandbox:latest";

async function mockDaemon(page: Page, pull: Record<string, unknown>) {
  await mockStaticApis(page);
  await page.route(/\/api\/sessions(\?.*)?$/, (r) =>
    r.fulfill({
      headers: { "aoe-runtime-epoch": "mock-runtime", "aoe-runtime-revision": "1" },
      json: { sessions: [], workspace_ordering: [] },
    }),
  );
  await page.route("**/api/sandbox/image-status**", (r) =>
    r.fulfill({
      json: {
        image: IMAGE,
        state: "current",
        dismissed: false,
        checks_enabled: true,
        sandbox_in_use: true,
        pull,
        pull_blocked: null,
        pull_command: `docker pull ${IMAGE}`,
        runtime: "Docker",
      },
    }),
  );
}

const noSideScroll = (page: Page) =>
  page.evaluate(() => document.documentElement.scrollWidth - document.documentElement.clientWidth);

test("at 375px a refused Cancel says so, and its Details fit on screen (#5751)", async ({ page }) => {
  await page.setViewportSize({ width: 375, height: 800 });
  await mockDaemon(page, { state: "running", phase: "downloading", layers_done: 3, layers_known: 7 });
  await page.route("**/api/sandbox/image-pull/cancel", (r) =>
    r.fulfill({
      status: 403,
      json: { error: "pull_disabled", message: "Pulling sandbox images from the web is off." },
    }),
  );
  await page.goto("/");
  const banner = page.getByTestId("sandbox-image-banner");
  await banner.getByRole("button", { name: "Cancel" }).click();
  await expect(banner.getByRole("status")).toHaveText("Downloading sandbox image… Couldn't cancel.");
  await banner.getByRole("button", { name: "Details" }).click();
  await expect(page.getByText("Pulling sandbox images from the web is off.")).toBeInViewport();
  for (const name of ["Cancel", "Details", "Hide sandbox image notice"]) {
    await expect(banner.getByRole("button", { name })).toBeInViewport();
  }
  expect(await noSideScroll(page)).toBeLessThanOrEqual(0);
});
