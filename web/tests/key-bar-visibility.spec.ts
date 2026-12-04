// Settings › Terminal › Key bar (#6435): "Only with keyboard" hides the phone key row until the keyboard opens,
// while the typing bar stays.

import { devices, type Page } from "@playwright/test";
import { test, expect, observeFor } from "./helpers/mockedTest";
import { openLiveSession } from "./helpers/liveTerminal";
import { mockTerminalApis, type MockHandle } from "./helpers/terminal-mocks";

test.use({ ...devices["iPhone 13"] });

test("Only with keyboard shows the key bar just while the keyboard is up", async ({ page }) => {
  const handle = await mockTerminalApis(page);
  await page.route("**/api/sessions/*/ensure", (r) => r.fulfill({ json: { ok: true } }));
  await openLiveSession(page, handle, {
    mobile: true,
    settings: { autoOpenKeyboard: false, mobileKeyBar: "keyboard" },
  });

  const keys = page.locator("[data-terminal-toolbar]");
  const bar = page.getByRole("button", { name: "Message pinch-test", exact: true });
  await expect(bar).toBeVisible();
  await expect(keys).toHaveCount(0);

  await bar.tap();
  await expect(keys).toBeVisible();
  await page.getByRole("button", { name: "Close keyboard" }).tap();
  await expect(keys).toHaveCount(0);
  await expect(bar).toBeVisible();
});

const resizeCount = (handle: MockHandle) =>
  handle.liveMessages.filter((m) => m.toString("utf8").includes('"type":"resize"')).length;
const paneHeight = (page: Page) =>
  page.evaluate(() => document.querySelector("[data-live-terminal]")?.getBoundingClientRect().height ?? 0);

// The tap shows the key bar before iOS reports the keyboard, so the pane shrinks with nothing occluding it yet.
test("showing and hiding the key bar never resizes tmux", async ({ page }) => {
  const handle = await mockTerminalApis(page);
  await page.route("**/api/sessions/*/ensure", (r) => r.fulfill({ json: { ok: true } }));
  await openLiveSession(page, handle, {
    mobile: true,
    settings: { autoOpenKeyboard: false, mobileKeyBar: "keyboard" },
  });
  await expect.poll(() => resizeCount(handle)).toBeGreaterThan(0);
  const keys = page.locator("[data-terminal-toolbar]");
  await expect(keys).toHaveCount(0);
  const baseline = resizeCount(handle);
  const tall = await paneHeight(page);

  await page.getByRole("button", { name: "Message pinch-test", exact: true }).tap();
  await expect(keys).toBeVisible();
  await expect.poll(() => paneHeight(page)).toBeLessThan(tall);
  await observeFor(page, 800, async () => {
    expect(resizeCount(handle), "the key bar showing must not resize tmux").toBe(baseline);
  });

  await page.getByRole("button", { name: "Close keyboard" }).tap();
  await expect(keys).toHaveCount(0);
  await expect.poll(() => paneHeight(page)).toBeGreaterThanOrEqual(tall - 1);
  await observeFor(page, 800, async () => {
    expect(resizeCount(handle), "the key bar hiding must not resize tmux").toBe(baseline);
  });
});
