// Settings › Terminal › Key bar (#6435), the Daemon's web.mobile_key_bar: "Only with keyboard" hides the phone key
// row until the keyboard opens, while the bottom row stays, keeping the row's gap above the bottom edge.

import { devices, type Page } from "@playwright/test";
import { test, expect, observeFor } from "./helpers/mockedTest";
import { openLiveSession } from "./helpers/liveTerminal";
import { mockTerminalApis, type MockHandle } from "./helpers/terminal-mocks";
import { mockSettingsApis } from "./helpers/apiMocks";

test.use({ ...devices["iPhone 13"] });

test("Only with keyboard shows the key bar just while the keyboard is up", async ({ page }) => {
  const handle = await mockTerminalApis(page);
  await keyBarOnlyWithKeyboard(page);
  await page.route("**/api/sessions/*/ensure", (r) => r.fulfill({ json: { ok: true } }));
  await openLiveSession(page, handle, { mobile: true, settings: { autoOpenKeyboard: false } });

  const keys = page.locator("[data-terminal-toolbar]");
  // The row's first button: Type in terminal, or Hide keyboard once it steps aside; both are the row's height.
  const bar = page.locator("[data-terminal-typing-bar]").getByRole("button").first();
  await expect(bar).toBeVisible();
  await expect(keys).toHaveCount(0);
  // The row's gap stays under the bar, so its bottom border isn't cut off at the screen edge.
  const viewportBottom = page.viewportSize()!.height;
  const gapBelowBar = async (below: number) => below - (await bar.boundingBox().then((b) => b!.y + b!.height));
  const gapAlone = await gapBelowBar(viewportBottom);
  // The key row's 0.375rem top padding above its keys; Chromium reports no safe-area inset to add.
  expect(gapAlone, "gap between the bar and the screen edge").toBeCloseTo(6, 0);
  // The terminal reads the same gap from the shared token to size tmux without a key row that comes and goes.
  const token = await page.evaluate(() =>
    getComputedStyle(document.documentElement).getPropertyValue("--typing-bar-edge-gap").trim(),
  );
  expect(token, "--typing-bar-edge-gap resolves to the bar's padding").toBe(
    await page.locator("[data-bottom-edge]").evaluate((el) => getComputedStyle(el).paddingBottom),
  );

  await bar.tap();
  await expect(keys).toBeVisible();
  expect(
    await gapBelowBar((await keys.getByRole("button").first().boundingBox())!.y),
    "the same gap above the key row",
  ).toBeCloseTo(gapAlone, 0);
  await page.getByRole("button", { name: "Hide keyboard" }).tap();
  await expect(keys).toHaveCount(0);
  await expect(bar).toBeVisible();

  // A failed settings read keeps Only with keyboard: the row must not show until a later read selects Always.
  await page.evaluate(() => {
    const w = window as Window & { keyRowShownAt?: number[] };
    const shownAt: number[] = (w.keyRowShownAt = []);
    let shown = false;
    new MutationObserver(() => {
      const now = document.querySelector("[data-terminal-toolbar]") !== null;
      if (now && !shown) shownAt.push(performance.now());
      shown = now;
    }).observe(document.body, { childList: true, subtree: true });
  });
  await page.route("**/api/settings", (r) => r.fulfill({ status: 500 }));
  await settingsChanged(page);
  await page.route("**/api/settings", (r) => r.fulfill({ json: { web: { mobile_key_bar: "always" } } }));
  const goodReadAt = await settingsChanged(page);
  await expect(keys).toBeVisible();
  const shownAt = await page.evaluate(() => (window as Window & { keyRowShownAt?: number[] }).keyRowShownAt ?? []);
  expect(
    shownAt.filter((t) => t < goodReadAt),
    "the key row stayed hidden through the failed refresh",
  ).toEqual([]);
});

/** Fires a settings change and returns, in page time, when it fired, once a settings read it started has finished
 *  and two frames have rendered since, so that read's result has been committed. */
async function settingsChanged(page: Page): Promise<number> {
  return page.evaluate(async () => {
    const reads = () => performance.getEntriesByName(new URL("/api/settings", location.href).href).length;
    const before = reads();
    const firedAt = performance.now();
    window.dispatchEvent(new Event("aoe:settings-changed"));
    while (reads() === before) await new Promise((resolve) => setTimeout(resolve, 10));
    for (let frame = 0; frame < 2; frame++) await new Promise((resolve) => requestAnimationFrame(resolve));
    return firedAt;
  });
}

/** The Daemon's settings with Key bar set to Only with keyboard; after mockTerminalApis, so this route wins. */
async function keyBarOnlyWithKeyboard(page: Page) {
  await page.route("**/api/settings", (r) => r.fulfill({ json: { web: { mobile_key_bar: "keyboard" } } }));
}

const resizeCount = (handle: MockHandle) =>
  handle.liveMessages.filter((m) => m.toString("utf8").includes('"type":"resize"')).length;
const paneHeight = (page: Page) =>
  page.evaluate(() => document.querySelector("[data-live-terminal]")?.getBoundingClientRect().height ?? 0);

// The tap shows the key bar before iOS reports the keyboard, so the pane shrinks with nothing occluding it yet.
test("showing and hiding the key bar never resizes tmux", async ({ page }) => {
  const handle = await mockTerminalApis(page);
  await keyBarOnlyWithKeyboard(page);
  await page.route("**/api/sessions/*/ensure", (r) => r.fulfill({ json: { ok: true } }));
  await openLiveSession(page, handle, { mobile: true, settings: { autoOpenKeyboard: false } });
  await expect.poll(() => resizeCount(handle)).toBeGreaterThan(0);
  const keys = page.locator("[data-terminal-toolbar]");
  await expect(keys).toHaveCount(0);
  const baseline = resizeCount(handle);
  const tall = await paneHeight(page);

  await page
    .getByRole("button", { name: "Type in terminal. Opens the keyboard; keys go straight to pinch-test", exact: true })
    .tap();
  await expect(keys).toBeVisible();
  await expect.poll(() => paneHeight(page)).toBeLessThan(tall);
  await observeFor(page, 800, async () => {
    expect(resizeCount(handle), "the key bar showing must not resize tmux").toBe(baseline);
  });

  await page.getByRole("button", { name: "Hide keyboard" }).tap();
  await expect(keys).toHaveCount(0);
  await expect.poll(() => paneHeight(page)).toBeGreaterThanOrEqual(tall - 1);
  await observeFor(page, 800, async () => {
    expect(resizeCount(handle), "the key bar hiding must not resize tmux").toBe(baseline);
  });
});

test("Settings › Terminal saves Key bar to the Daemon, for every browser", async ({ page }) => {
  const patches: unknown[] = [];
  let saved = "always";
  await mockSettingsApis(page, {
    schema: [
      {
        section: "web",
        field: "mobile_key_bar",
        label: "Key bar",
        summary: "Only with keyboard hides the phone key row while the keyboard is closed; the typing bar stays.",
        widget: {
          kind: "select",
          options: [
            { value: "always", label: "Always" },
            { value: "keyboard", label: "Only with keyboard" },
          ],
        },
        category: "web",
        description: "",
        advanced: false,
        profile_overridable: false,
        web_only: true,
        web_tab: "terminal",
        validation: { rule: "none" },
        web_write: { policy: "allow" },
      },
    ],
    settings: () => ({ web: { mobile_key_bar: saved } }),
  });
  await page.route(
    (url) => url.pathname === "/api/settings",
    (route) => {
      if (route.request().method() !== "PATCH") return route.fallback();
      const body = route.request().postDataJSON() as { web: { mobile_key_bar: string } };
      patches.push(body);
      saved = body.web.mobile_key_bar;
      return route.fulfill({ json: { ok: true } });
    },
  );
  await page.goto("/settings/web-terminal");

  const select = page.getByRole("combobox").filter({ has: page.getByRole("option", { name: "Only with keyboard" }) });
  await expect(select).toHaveValue("always");
  await select.selectOption("keyboard");
  await expect.poll(() => patches).toEqual([{ web: { mobile_key_bar: "keyboard" } }]);
});
