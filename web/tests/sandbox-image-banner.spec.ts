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

for (const width of [1280, 375]) {
  test(`at ${width}px focus goes from the hidden notice to its chip and back (#6112)`, async ({ page }) => {
    await page.setViewportSize({ width, height: 800 });
    await mockDaemon(page, { state: "running", phase: "downloading", layers_done: 3, layers_known: 7 });
    await page.goto("/");
    const hide = page.getByRole("button", { name: "Hide sandbox image notice" });
    const chip = page.getByTestId("sandbox-pull-chip");
    await hide.focus();
    await page.keyboard.down("Enter");
    await expect(chip).toBeFocused();
    // A held Enter repeats on the chip, which must not bring the notice back.
    await page.keyboard.down("Enter");
    await page.keyboard.up("Enter");
    await expect(hide).toBeHidden();
    await chip.press("Enter");
    await expect(hide).toBeFocused();

    // With focus elsewhere, neither swap moves it.
    await hide.blur();
    await hide.dispatchEvent("click");
    await expect(chip).toBeVisible();
    await expect(chip).not.toBeFocused();
    await chip.dispatchEvent("click");
    await expect(hide).toBeVisible();
    await expect(hide).not.toBeFocused();
  });
}

for (const [path, back] of [
  ["/settings", "Back"],
  ["/settings/idle-and-sleep", "All settings"],
  ["/plugins/acme.board/board", "Back"],
] as const) {
  test(`at 375px ${path} takes the focus on its own Back, since it hides the chip`, async ({ page }) => {
    await page.setViewportSize({ width: 375, height: 800 });
    await mockDaemon(page, { state: "running", phase: "downloading", layers_done: 3, layers_known: 7 });
    const url = "/api/plugins/acme.board/pages/board";
    const pages = [{ plugin_id: "acme.board", id: "board", title: "Board", icon: "kanban", url, capabilities: [] }];
    await page.route("**/api/plugins/ui-state", (r) => r.fulfill({ json: { entries: [], notifications: [], pages } }));
    await page.route(`**${url}/ticket`, (r) => r.fulfill({ status: 204 }));
    await page.route(`**${url}`, (r) => r.fulfill({ contentType: "text/html", body: "<p>Board</p>" }));
    await page.goto(path);
    const hide = page.getByRole("button", { name: "Hide sandbox image notice" });
    await hide.focus();
    await page.keyboard.down("Enter");
    await expect(hide).toBeHidden();
    await expect(page.getByRole("button", { name: back, exact: true })).toBeFocused();
    // A held Enter repeats on Back, which must not leave the page.
    await page.keyboard.down("Enter");
    await page.keyboard.up("Enter");
    await expect(page).toHaveURL(path);
  });
}

test("the top bar's menu takes the focus when the download ends under a more urgent banner", async ({ page }) => {
  const pull = { state: "running", phase: "downloading", layers_done: 3, layers_known: 7 };
  await mockDaemon(page, pull);
  await page.route("**/api/system/update-status", (r) =>
    r.fulfill({
      json: { update_check_mode: "notify", current_version: "1.0.0", latest_version: "1.1.0", update_available: true },
    }),
  );
  await page.goto("/");
  const chip = page.getByTestId("sandbox-pull-chip");
  await chip.focus();
  pull.state = "done";
  await expect(chip).toHaveCount(0);
  await expect(page.getByRole("button", { name: "More options" })).toBeFocused();
});
