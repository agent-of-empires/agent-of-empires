// A phone's composer keeps mode, model, effort, toggles and provider behind compact chips and bottom sheets (#6990).

import type { Locator, Page } from "@playwright/test";
import {
  configOptionsUpdated,
  mockAcpSession,
  openStructuredSession,
  usageUpdated,
  waitForComposerConnected,
} from "./helpers/acpMock";
import { test, expect } from "./helpers/mockedTest";
import { iPhone13 } from "./helpers/viewports";

test.use(iPhone13);

const MODE = {
  id: "mode",
  name: "Mode",
  category: "mode",
  current_value: "code",
  options: [
    { value: "code", name: "Code" },
    { value: "plan", name: "Plan", description: "Plan first, no edits applied" },
  ],
};
const MODEL = {
  id: "model",
  name: "Model",
  category: "model",
  current_value: "claude-opus-4-7",
  options: [
    { value: "claude-opus-4-7", name: "Claude Opus 4.7" },
    { value: "claude-sonnet-4-6", name: "Claude Sonnet 4.6" },
  ],
};
const EFFORT = {
  id: "effort",
  name: "Effort",
  category: "thought_level",
  current_value: "low",
  options: [
    { value: "low", name: "Low" },
    { value: "high", name: "High" },
  ],
};
const FAST = {
  id: "fast",
  name: "Fast mode",
  category: "model_config",
  current_value: "off",
  options: [
    { value: "off", name: "Off" },
    { value: "on", name: "On" },
  ],
};

const values: Record<string, string> = {
  mode: "code",
  model: "claude-opus-4-7",
  effort: "low",
  fast: "off",
};

function snapshot() {
  return configOptionsUpdated([
    { ...MODE, current_value: values.mode },
    { ...MODEL, current_value: values.model },
    { ...EFFORT, current_value: values.effort },
    { ...FAST, current_value: values.fast },
  ]);
}

async function openPhoneComposer(
  page: Page,
  authStatus: Record<string, unknown> = { kind: "account", label: "Claude Max", account: { plan: "max" } },
) {
  Object.assign(values, { mode: "code", model: "claude-opus-4-7", effort: "low", fast: "off" });
  const mock = await mockAcpSession(page, {
    title: "phone-composer-options",
    sessionFields: { acp_agent: "claude" },
    initialEvents: [
      snapshot(),
      { AuthStatusUpdated: { status: authStatus } },
      usageUpdated({ used: 100_000, size: 200_000, cost: null }),
    ],
    onConfigOption: (body) => {
      values[body.config_id] = body.value;
      return [snapshot()];
    },
  });
  await page.route("**/api/sessions/*/acp-default-model", (r) =>
    r.fulfill({ json: { profile: "default", agent_key: "claude", model: null, pinned: false } }),
  );
  await openStructuredSession(page, mock);
  await expect(page.getByTestId("composer-options-chip")).toBeVisible({ timeout: 10_000 });
  return mock;
}

async function swipeDown(page: Page, on: Locator) {
  const box = (await on.boundingBox())!;
  const x = box.x + box.width / 2;
  const y = box.y + 16;
  const cdp = await page.context().newCDPSession(page);
  const send = (type: "touchStart" | "touchMove" | "touchEnd", yy?: number) =>
    cdp.send("Input.dispatchTouchEvent", { type, touchPoints: yy === undefined ? [] : [{ x, y: yy }] });
  await send("touchStart", y);
  for (let dy = 20; dy <= 100; dy += 20) await send("touchMove", y + dy);
  await send("touchEnd");
}

test("the phone footer keeps mode and options in compact chips on one row", async ({ page }) => {
  await openPhoneComposer(page);

  await expect(page.getByTestId("config-option-model")).toHaveCount(0);
  await expect(page.getByTestId("config-option-effort")).toHaveCount(0);
  const modeChip = page.getByTestId("composer-mode-chip");
  await expect(modeChip).toContainText("Code");
  const optionsChip = page.getByTestId("composer-options-chip");
  await expect(optionsChip).toHaveText("Options");

  const footer = page.getByTestId("composer-footer");
  const footerBox = (await footer.boundingBox())!;
  const modeBox = (await modeChip.boundingBox())!;
  const optionsBox = (await optionsChip.boundingBox())!;
  const sendBox = (await page.getByRole("button", { name: "Send message" }).boundingBox())!;
  expect(footerBox.height).toBeLessThan(60);
  expect(modeBox.height).toBeGreaterThanOrEqual(44);
  expect(optionsBox.height).toBeGreaterThanOrEqual(44);
  expect(Math.abs(modeBox.y - optionsBox.y)).toBeLessThan(6);
  expect(modeBox.y + modeBox.height).toBeGreaterThan(sendBox.y);
  expect(sendBox.y + sendBox.height).toBeGreaterThan(modeBox.y);
  expect(await footer.evaluate((el) => el.scrollWidth - el.clientWidth)).toBeLessThanOrEqual(0);
});

test("the Mode sheet lists the channel's modes, switches mode and returns focus to the chip", async ({ page }) => {
  const mock = await openPhoneComposer(page);
  const chip = page.getByTestId("composer-mode-chip");
  await chip.tap();
  const sheet = page.getByRole("dialog", { name: "Mode" });
  await expect(sheet).toBeVisible();
  const plan = sheet.getByTestId("mobile-mode-option-plan");
  await expect(sheet.getByTestId("mobile-mode-option-code")).toHaveAttribute("aria-checked", "true");
  await plan.tap();
  await expect.poll(() => mock.configOptionBodies).toContainEqual({ config_id: "mode", value: "plan" });
  await expect(plan).toHaveAttribute("aria-checked", "true");

  await page.keyboard.press("Escape");
  await expect(sheet).toBeHidden();
  await expect(chip).toBeFocused();
  await expect(chip).toContainText("Plan");

  // Backdrop and swipe both close too.
  await chip.tap();
  await expect(sheet).toBeVisible();
  await page.getByTestId("mode-sheet-backdrop").click({ position: { x: 10, y: 10 } });
  await expect(sheet).toBeHidden();
  await chip.tap();
  await expect(sheet).toBeVisible();
  await swipeDown(page, sheet);
  await expect(sheet).toBeHidden();
  await expect(chip).toBeFocused();
});

test("the Run options sheet groups model, effort, toggles and provider, and marks changed options", async ({
  page,
}) => {
  const mock = await openPhoneComposer(page);
  const chip = page.getByTestId("composer-options-chip");
  await chip.tap();
  const sheet = page.getByRole("dialog", { name: "Run options" });
  await expect(sheet).toBeVisible();
  await expect(sheet).toContainText("For this Session's next message.");
  await expect(sheet.getByTestId("mobile-option-row-model")).toContainText("Claude Opus 4.7");
  await expect(sheet.getByTestId("mobile-option-row-effort")).toContainText("Low");
  await expect(sheet.getByTestId("mobile-option-toggle-fast")).toHaveAttribute("aria-checked", "false");
  await expect(sheet.getByTestId("mobile-option-row-aoe-provider")).toContainText("Host default");
  await expect(sheet.getByTestId("mobile-options-plan-line")).toContainText("Signed in with Claude Max");
  await expect(sheet.getByTestId("mobile-options-plan-line")).toContainText("50%");
  await expect(sheet.getByTestId("mobile-options-defaults")).toContainText("Defaults for new Sessions");
  expect((await sheet.getByTestId("mobile-options-defaults").boundingBox())!.height).toBeGreaterThanOrEqual(44);
  await expect(sheet.locator("select, input, textarea")).toHaveCount(0);

  await sheet.getByTestId("mobile-option-row-model").tap();
  await sheet.getByTestId("mobile-option-model-value-claude-sonnet-4-6").tap();
  await expect
    .poll(() => mock.configOptionBodies)
    .toContainEqual({
      config_id: "model",
      value: "claude-sonnet-4-6",
    });
  await expect(sheet.getByTestId("mobile-option-row-model")).toContainText("Changed for this Session");

  await sheet.getByTestId("mobile-option-row-effort").tap();
  await sheet.getByTestId("mobile-option-effort-value-high").tap();
  await expect.poll(() => mock.configOptionBodies).toContainEqual({ config_id: "effort", value: "high" });

  await sheet.getByTestId("mobile-option-toggle-fast").tap();
  await expect(sheet.getByTestId("mobile-option-toggle-fast")).toHaveAttribute("aria-checked", "true");
  await expect.poll(() => mock.configOptionBodies).toContainEqual({ config_id: "fast", value: "on" });

  await page.keyboard.press("Escape");
  await expect(sheet).toBeHidden();
  await expect(chip).toHaveAttribute("aria-label", "Options, changed for this Session");
  await expect(page.getByTestId("composer-options-dot")).toBeVisible();

  // Returning to the first values clears the marker.
  await chip.tap();
  await sheet.getByTestId("mobile-option-row-model").tap();
  await sheet.getByTestId("mobile-option-model-value-claude-opus-4-7").tap();
  await sheet.getByTestId("mobile-option-row-effort").tap();
  await sheet.getByTestId("mobile-option-effort-value-low").tap();
  await sheet.getByTestId("mobile-option-toggle-fast").tap();
  await expect.poll(() => mock.configOptionBodies).toHaveLength(6);
  await page.keyboard.press("Escape");
  await expect(chip).toHaveAttribute("aria-label", "Options");
  await expect(page.getByTestId("composer-options-dot")).toHaveCount(0);
});

test("a logged-out phone reaches the sign-in steps from the Options sheet in one tap", async ({ page }) => {
  await openPhoneComposer(page, { kind: "none", label: "Not logged in" });
  await page.getByTestId("composer-options-chip").tap();
  const sheet = page.getByRole("dialog", { name: "Run options" });
  await expect(sheet.getByTestId("mobile-options-plan-line")).toContainText("50%");
  await sheet.getByRole("button", { name: "Not logged in" }).tap();
  await expect(page.getByRole("dialog", { name: /isn't signed in/ })).toBeVisible();
});

test("an auth-only phone keeps sign-in and usage in the footer with no Options chip", async ({ page }) => {
  const mock = await mockAcpSession(page, {
    title: "phone-auth-only",
    initialEvents: [
      { AuthStatusUpdated: { status: { kind: "none", label: "Not logged in" } } },
      usageUpdated({ used: 100_000, size: 200_000, cost: null }),
    ],
  });
  await openStructuredSession(page, mock);
  await waitForComposerConnected(page);
  await expect(page.getByTestId("composer-options-chip")).toHaveCount(0);
  await expect(page.getByTestId("composer-usage")).toContainText("50%");
  await page.getByRole("button", { name: "Not logged in" }).tap();
  await expect(page.getByRole("dialog", { name: /isn't signed in/ })).toBeVisible();
});

test("the sign-in panel stays inside the viewport over a one-row Options sheet", async ({ page }) => {
  const mock = await mockAcpSession(page, {
    title: "phone-one-row-sign-in",
    sessionFields: { acp_agent: "codex" },
    about: { read_only: true },
    initialEvents: [
      configOptionsUpdated([MODEL]),
      { AuthStatusUpdated: { status: { kind: "none", label: "Not logged in" } } },
    ],
  });
  await openStructuredSession(page, mock);
  await page.getByTestId("composer-options-chip").tap();
  const sheet = page.getByRole("dialog", { name: "Run options" });
  await expect(sheet.getByTestId("mobile-option-row-model")).toBeVisible();
  await sheet.getByRole("button", { name: "Not logged in" }).tap();
  const panel = page.getByTestId("sign-in-popover");
  await expect(panel.getByRole("heading", { name: /isn't signed in/ })).toBeVisible();
  await expect(panel.getByTestId("sign-in-command")).toHaveText("codex login");
  const viewport = page.viewportSize()!;
  for (const locator of [
    panel,
    panel.getByRole("heading"),
    panel.getByTestId("sign-in-command"),
    panel.getByRole("button", { name: "Copy command" }),
  ]) {
    const box = (await locator.boundingBox())!;
    expect(box.y).toBeGreaterThanOrEqual(0);
    expect(box.y + box.height).toBeLessThanOrEqual(viewport.height);
  }
});

test("the phone footer keeps its chips and Send on one row at 320px", async ({ browser }) => {
  const context = await browser.newContext({ ...iPhone13, viewport: { width: 320, height: 568 } });
  const page = await context.newPage();
  try {
    await openPhoneComposer(page);
    const footer = page.getByTestId("composer-footer");
    const boxes = await Promise.all(
      [
        page.getByTestId("composer-mode-chip"),
        page.getByTestId("composer-options-chip"),
        page.getByRole("button", { name: "Send message" }),
      ].map(async (locator) => (await locator.boundingBox())!),
    );
    for (const box of boxes.slice(1)) {
      expect(box.y).toBeLessThan(boxes[0]!.y + boxes[0]!.height);
      expect(boxes[0]!.y).toBeLessThan(box.y + box.height);
    }
    expect((await footer.boundingBox())!.height).toBeLessThan(64);
    expect(await footer.evaluate((el) => el.scrollWidth - el.clientWidth)).toBeLessThanOrEqual(0);
  } finally {
    await context.close();
  }
});

test("the phone footer keeps Stop and Send on one row at 320px mid-turn", async ({ browser }) => {
  const context = await browser.newContext({ ...iPhone13, viewport: { width: 320, height: 568 } });
  const page = await context.newPage();
  try {
    const mock = await mockAcpSession(page, {
      title: "phone-turn-320",
      sessionFields: { acp_agent: "claude" },
      reducedState: { turn_active: true },
      initialEvents: [configOptionsUpdated([MODE, MODEL, EFFORT, FAST])],
    });
    await openStructuredSession(page, mock);
    const footer = page.getByTestId("composer-footer");
    const boxes = await Promise.all(
      [
        page.getByTestId("composer-mode-chip"),
        page.getByTestId("composer-options-chip"),
        page.getByRole("button", { name: "Stop" }),
        page.getByRole("button", { name: /follow-up message|current turn/ }),
      ].map(async (locator) => (await locator.boundingBox())!),
    );
    for (const box of boxes.slice(1)) {
      expect(box.y).toBeLessThan(boxes[0]!.y + boxes[0]!.height);
      expect(boxes[0]!.y).toBeLessThan(box.y + box.height);
    }
    expect(await footer.evaluate((el) => el.scrollWidth - el.clientWidth)).toBeLessThanOrEqual(0);
  } finally {
    await context.close();
  }
});

test("a touch-only tablet keeps the desktop controls", async ({ browser }) => {
  const context = await browser.newContext({ ...iPhone13, viewport: { width: 820, height: 1180 } });
  const page = await context.newPage();
  try {
    const mock = await mockAcpSession(page, {
      title: "touch-tablet",
      initialEvents: [configOptionsUpdated([MODE, MODEL, EFFORT, FAST])],
    });
    await openStructuredSession(page, mock);
    await waitForComposerConnected(page);
    await expect(page.getByTestId("config-option-model")).toBeVisible();
    await expect(page.getByTestId("composer-options-chip")).toHaveCount(0);
  } finally {
    await context.close();
  }
});
