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
import { CODEX_PROFILE } from "../src/lib/__tests__/agentProfileFixtures";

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
  worker: Pick<Parameters<typeof mockAcpSession>[1], "workerState" | "nativeAvailable" | "promptWakeEligible"> = {},
) {
  Object.assign(values, { mode: "code", model: "claude-opus-4-7", effort: "low", fast: "off" });
  const mock = await mockAcpSession(page, {
    ...worker,
    title: "phone-composer-options",
    sessionFields: { acp_agent: "claude" },
    initialEvents: [
      { AcpSessionAssigned: { acp_session_id: "acp-story" } },
      { PromptCapabilities: { image: true, audio: false, embedded_context: true, steering: false } },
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
  await page.evaluate(() => document.fonts.ready);

  const footer = page.getByTestId("composer-footer");
  const footerBox = (await footer.boundingBox())!;
  const modeBox = (await modeChip.boundingBox())!;
  const optionsBox = (await optionsChip.boundingBox())!;
  const sendBox = (await page.getByRole("button", { name: "Send message" }).boundingBox())!;
  expect(footerBox.height).toBeLessThan(60);
  expect(modeBox.height).toBeGreaterThanOrEqual(44);
  expect(optionsBox.height).toBeGreaterThanOrEqual(44);
  for (const name of ["Add to your message", "Dictate"]) {
    const box = (await page.getByRole("button", { name }).boundingBox())!;
    expect(box.height).toBeGreaterThanOrEqual(44);
    expect(box.width).toBeGreaterThanOrEqual(44);
  }
  for (const name of ["Add file context (@)", "Slash command (/)", /Attach files/]) {
    await expect(page.getByRole("button", { name })).toHaveCount(0);
  }
  expect(Math.abs(modeBox.y - optionsBox.y)).toBeLessThan(6);
  expect(sendBox.height).toBeGreaterThanOrEqual(44);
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
  await expect(sheet.getByTestId("mobile-mode-option-code")).toHaveAttribute("aria-pressed", "true");
  await plan.tap();
  await expect.poll(() => mock.configOptionBodies).toContainEqual({ config_id: "mode", value: "plan" });
  await expect(plan).toHaveAttribute("aria-pressed", "true");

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

test("withdrawing Native closes the Mode sheet without stealing focus when it recovers", async ({ page }) => {
  const mock = await openPhoneComposer(page);
  const chip = page.getByTestId("composer-mode-chip");
  const input = page.getByRole("textbox", { name: /Send a message/ });
  const sheet = page.getByRole("dialog", { name: "Mode" });
  await chip.tap();
  await expect(sheet).toBeFocused();

  mock.sendReducedState({ connection_ready: false });
  await expect(chip).toBeDisabled();
  await expect(sheet).toHaveCount(0);
  await expect(page.getByTestId("composer-options-chip")).toBeFocused();
  await input.fill("keep this draft");

  mock.sendReducedState({ connection_ready: true });
  await expect(chip).toBeEnabled();
  await expect(chip).toHaveAttribute("aria-expanded", "false");
  await expect(sheet).toHaveCount(0);
  await expect(input).toBeFocused();
  await expect(input).toHaveValue("keep this draft");
  await chip.tap();
  await expect(sheet).toBeFocused();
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
  await expect(sheet.getByTestId("mobile-option-row-model")).toContainText("Changed since you opened this");

  await sheet.getByTestId("mobile-option-row-effort").tap();
  await sheet.getByTestId("mobile-option-effort-value-high").tap();
  await expect.poll(() => mock.configOptionBodies).toContainEqual({ config_id: "effort", value: "high" });

  await sheet.getByTestId("mobile-option-toggle-fast").tap();
  await expect(sheet.getByTestId("mobile-option-toggle-fast")).toHaveAttribute("aria-checked", "true");
  await expect.poll(() => mock.configOptionBodies).toContainEqual({ config_id: "fast", value: "on" });

  await page.keyboard.press("Escape");
  await expect(sheet).toBeHidden();
  await expect(chip).toHaveAttribute("aria-label", "Options, changed since you opened this");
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

test("an open phone sheet loses native controls until the current receipt returns", async ({ page }) => {
  const mock = await openPhoneComposer(page);
  await page.getByTestId("composer-options-chip").tap();
  const model = page.getByTestId("mobile-option-row-model");
  await model.tap();
  const choice = page.getByTestId("mobile-option-model-value-claude-sonnet-4-6");
  await expect(choice).toBeEnabled();
  mock.setNativeState({ ready: false });
  await expect(choice).toBeDisabled();
  await expect(page.getByTestId("mobile-option-toggle-fast")).toBeDisabled();
  await expect(page.getByTestId("composer-mode-chip")).toBeDisabled();
  await expect(page.getByTestId("mobile-option-row-aoe-provider")).toBeEnabled();
  mock.setNativeState({ ready: true });
  await expect(choice).toBeEnabled();
});

test("a sleeping agent takes a model or effort for its next start, and nothing else", async ({ page }) => {
  const asleep = { workerState: "absent", nativeAvailable: false, promptWakeEligible: true } as const;
  const mock = await openPhoneComposer(page, undefined, asleep);
  await expect(page.getByTestId("composer-mode-chip")).toBeDisabled();
  await page.getByTestId("composer-options-chip").tap();
  await expect(page.getByTestId("mobile-option-toggle-fast")).toBeDisabled();
  for (const [id, value] of [
    ["model", "claude-sonnet-4-6"],
    ["effort", "high"],
  ]) {
    await page.getByTestId(`mobile-option-row-${id}`).tap();
    await page.getByTestId(`mobile-option-${id}-value-${value}`).tap();
    await expect.poll(() => mock.configOptionBodies).toContainEqual({ config_id: id, value });
  }
  await expect(page.getByTestId("mobile-option-row-effort")).toContainText("High");
});

test("a logged-out phone reaches the sign-in steps from the Options sheet in one tap", async ({ page }) => {
  await openPhoneComposer(page, { kind: "none", label: "Not logged in" });
  await expect(page.getByTestId("composer-footer").getByRole("button", { name: "Not logged in" })).toBeVisible();
  await page.getByTestId("composer-options-chip").tap();
  const sheet = page.getByRole("dialog", { name: "Run options" });
  await expect(sheet.getByTestId("mobile-options-plan-line")).toContainText("50%");
  await sheet.getByRole("button", { name: "Not logged in" }).tap();
  await expect(page.getByRole("dialog", { name: /isn't signed in/ })).toBeVisible();
});

test("an auth-only phone keeps sign-in and usage in the footer with no Options chip", async ({ page }) => {
  const mock = await mockAcpSession(page, {
    title: "phone-auth-only",
    sessionFields: { acp_agent: "codex" },
    initialEvents: [
      { AuthStatusUpdated: { status: { kind: "none", label: "Not logged in" } } },
      usageUpdated({ used: 100_000, size: 200_000, cost: null }),
    ],
  });
  await openStructuredSession(page, mock);
  await waitForComposerConnected(page);
  await expect(page.getByTestId("composer-options-chip")).toHaveCount(0);
  await expect(page.getByTestId("composer-usage")).toContainText("50%");
  const signIn = page.getByTestId("composer-footer").getByRole("button", { name: "Not logged in" });
  await expect(signIn).toBeVisible();
  expect((await signIn.boundingBox())!.height).toBeGreaterThanOrEqual(44);
  await signIn.tap();
  await expect(page.getByRole("dialog", { name: /isn't signed in/ })).toBeVisible();
});

test("an unanswered message opens the steps at the footer, and the Options sheet doesn't open them again", async ({
  page,
}) => {
  const mock = await mockAcpSession(page, {
    title: "phone-unanswered",
    acpSessionId: "acp-story",
    initialEvents: [
      configOptionsUpdated([MODEL]),
      { UserPromptSent: { text: "Say hello", prompt_id: "p-1" } },
      { AgentStartupError: { message: "ACP connection failed: Authentication required" } },
      { AuthStatusUpdated: { status: { kind: "none", label: "Not logged in" } } },
      { AcpSessionAssigned: { acp_session_id: "acp-story" } },
    ],
  });
  await openStructuredSession(page, mock);
  const steps = page.getByRole("dialog", { name: /isn't signed in/ });
  await expect(steps).toBeVisible();
  const box = (await steps.boundingBox())!;
  expect(box.x).toBeGreaterThanOrEqual(0);
  expect(box.x + box.width).toBeLessThanOrEqual(page.viewportSize()!.width);
  expect(box.y).toBeGreaterThanOrEqual(0);
  const field = (await page.locator("[data-session-composer] textarea").boundingBox())!;
  expect(box.y + box.height).toBeLessThanOrEqual(field.y);

  await page.getByTestId("composer-options-chip").tap();
  const sheet = page.getByRole("dialog", { name: "Run options" });
  await expect(sheet.getByRole("button", { name: "Not logged in" })).toBeVisible();
  await expect(steps).toHaveCount(0);

  // The Agent restarts, still signed out: the steps closed for this message stay closed.
  await page.keyboard.press("Escape");
  await expect(sheet).toBeHidden();
  const label = page.getByTestId("composer-footer").getByRole("button", { name: "Not logged in" });
  mock.pushEvents([{ AuthStatusUpdated: { status: null } }]);
  await expect(label).toHaveCount(0);
  mock.pushEvents([
    { AuthStatusUpdated: { status: { kind: "none", label: "Not logged in" } } },
    { AcpSessionAssigned: { acp_session_id: "acp-story" } },
  ]);
  await expect(label).toBeVisible();
  await expect(steps).toHaveCount(0);
});

test("the sign-in panel stays inside the viewport over a one-row Options sheet", async ({ page }) => {
  const mock = await mockAcpSession(page, {
    title: "phone-one-row-sign-in",
    sessionFields: { acp_agent: "codex", agent_profile: CODEX_PROFILE },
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

test("the + sheet groups attach, mention and command, and puts the trigger at the caret", async ({ page }) => {
  await openPhoneComposer(page);
  const trigger = page.getByRole("button", { name: "Add to your message" });
  await trigger.tap();
  const sheet = page.getByRole("dialog", { name: "Add to your message" });
  await expect(sheet).toBeVisible();
  await expect(sheet).toContainText("You can also type @ or / in the message.");
  await expect(sheet.getByTestId("mobile-add-attach")).toContainText("Photo, camera or file · images, files");
  await expect(sheet.locator("select, input, textarea")).toHaveCount(0);

  const chooser = page.waitForEvent("filechooser");
  await sheet.getByTestId("mobile-add-attach").tap();
  await (await chooser).setFiles({ name: "note.txt", mimeType: "text/plain", buffer: Buffer.from("hello") });
  await expect(sheet).toBeHidden();
  await expect(page.getByText("note.txt", { exact: true })).toBeVisible();

  const box = page.getByRole("textbox", { name: /Send a message/i });
  await trigger.tap();
  await page.getByTestId("mobile-add-mention").tap();
  await expect(sheet).toBeHidden();
  await expect(box).toHaveValue("@");

  await trigger.tap();
  await page.getByTestId("mobile-add-command").tap();
  await expect(box).toHaveValue("@ /");
  await expect(box).toBeFocused();
});

test("an open sheet sits on body, so the composer collapse toggle cannot cover it", async ({ page }) => {
  await openPhoneComposer(page);
  const trigger = page.getByRole("button", { name: "Add to your message" });
  await trigger.tap();
  const sheet = page.getByRole("dialog", { name: "Add to your message" });
  await expect(sheet).toBeVisible();
  expect(
    await sheet.evaluate((el) => el.parentElement?.parentElement === document.body && el.closest("[inert]") === null),
  ).toBe(true);

  const toggle = page.getByTestId("composer-collapse-toggle");
  const box = (await toggle.boundingBox())!;
  await page.touchscreen.tap(box.x + box.width / 2, box.y + box.height / 2);
  await expect(sheet).toBeHidden();
  await expect(toggle).toHaveAttribute("aria-expanded", "true");
  await trigger.tap();
  await expect(sheet).toBeVisible();
});

test("a long mode name and a running turn keep the phone footer on one row", async ({ page }) => {
  const modeOptions = [
    { value: "code", name: "Code" },
    { value: "bypass", name: "Bypass Permissions" },
  ];
  let mode = "code";
  const options = () => configOptionsUpdated([{ ...MODE, current_value: mode, options: modeOptions }]);
  const mock = await mockAcpSession(page, {
    title: "phone-footer-fit",
    sessionFields: { acp_agent: "claude" },
    initialEvents: [
      { AcpSessionAssigned: { acp_session_id: "acp-story" } },
      { PromptCapabilities: { image: true, audio: false, embedded_context: true, steering: false } },
      options(),
      { AuthStatusUpdated: { status: { kind: "account", label: "Claude Max", account: { plan: "max" } } } },
    ],
    onConfigOption: (body) => {
      if (body.config_id === "mode") mode = body.value;
      return [options()];
    },
  });
  await page.route("**/api/sessions/*/acp-default-model", (r) =>
    r.fulfill({ json: { profile: "default", agent_key: "claude", model: null, pinned: false } }),
  );
  await page.route("**/api/sessions/*/acp/prompt", () => {});
  await openStructuredSession(page, mock);
  await waitForComposerConnected(page);

  await page.getByTestId("composer-mode-chip").tap();
  await page.getByTestId("mobile-mode-option-bypass").tap();
  await page.keyboard.press("Escape");
  await expect(page.getByTestId("composer-mode-chip")).toContainText("Bypass Permissions");

  const box = page.getByRole("textbox", { name: /Send a message/i });
  await box.fill("hello");
  await page.getByRole("button", { name: "Send message" }).click();
  await expect(page.getByRole("button", { name: "Stop", exact: true })).toBeVisible();
  await expect(page.getByRole("button", { name: "Queue follow-up message" })).toBeVisible();
  await page.evaluate(() => document.fonts.ready);

  const footer = page.getByTestId("composer-footer");
  expect((await footer.boundingBox())!.height).toBeLessThan(60);
  expect(await footer.evaluate((el) => el.scrollWidth - el.clientWidth)).toBeLessThanOrEqual(0);
  for (const width of [390, 360]) {
    await page.setViewportSize({ width, height: 664 });
    let end = 0;
    for (const control of [
      page.getByRole("button", { name: "Add to your message" }),
      page.getByTestId("composer-mode-chip"),
      page.getByTestId("composer-options-chip"),
      page.getByRole("button", { name: "Stop", exact: true }),
      page.getByRole("button", { name: "Dictate" }),
      page.getByRole("button", { name: "Queue follow-up message" }),
    ]) {
      const bounds = (await control.boundingBox())!;
      expect(bounds.height).toBeGreaterThanOrEqual(44);
      expect(bounds.x).toBeGreaterThanOrEqual(end);
      end = bounds.x + bounds.width;
    }
    expect(end).toBeLessThanOrEqual(width);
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
