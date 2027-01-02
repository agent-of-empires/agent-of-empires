// The Structured view startup error banner's actions, keyboard order and a Retry that fails again.

import type { Page } from "@playwright/test";

import { test, expect, pressShortcut } from "./helpers/mockedTest";
import { mockAcpSession, openStructuredSession, waitForComposerConnected } from "./helpers/acpMock";

const MESSAGE =
  'Failed to start structured view agent "claude": acp client error: agent spawn failed: runner closed before Hello';

/** A Structured view Session whose agent failed to start, with install from the dashboard off. */
async function openFailedSession(page: Page) {
  const mock = await mockAcpSession(page, {
    agent: "claude",
    title: "story-startup-error",
    nativeAvailable: true,
  });
  const disables: string[] = [];
  await page.route("**/api/sessions/*/acp/disable", (r) => {
    disables.push(r.request().url());
    return r.fulfill({ json: {} });
  });
  await page.route("**/api/sessions/*/acp/terminal-check", (r) =>
    r.fulfill({ json: { context: "continues", reason: null, agent: "claude", container: null } }),
  );
  await page.route("**/api/sessions/*/acp/install-info", (r) =>
    r.fulfill({
      json: {
        agent: "claude",
        display_name: "Claude",
        install_command: "npm install -g @agentclientprotocol/claude-agent-acp@latest",
        npm_installable: true,
        install_allowed: false,
        sandboxed: false,
      },
    }),
  );
  await openStructuredSession(page, mock);
  await waitForComposerConnected(page);
  mock.setNativeState({ ready: false });
  mock.pushEvents([{ AgentStartupError: { message: MESSAGE } }]);
  const banner = page.getByTestId("startup-error-banner");
  await expect(banner.getByRole("heading", { name: "Claude couldn't start in Structured view" })).toBeVisible();
  await expect(banner.getByTestId("startup-error-banner-command")).toBeVisible();
  return { banner, disables };
}

test("Use Terminal view confirms through the switch-view dialog, in keyboard order", async ({ page }, testInfo) => {
  const { banner, disables } = await openFailedSession(page);

  await banner.getByRole("button", { name: "Copy" }).focus();
  for (const next of ["Retry", "Use Terminal view", "Details"]) {
    await page.keyboard.press("Tab");
    await expect(banner.getByRole("button", { name: next })).toBeFocused();
  }

  await page.keyboard.press("Shift+Tab");
  await page.keyboard.press("Enter");
  const dialog = page.getByTestId("switch-view-dialog");
  await expect(dialog).toBeVisible();
  await expect(dialog).toContainText("The conversation continues in the terminal");
  // The banner only opens the confirmation; the switch waits for it.
  expect(disables).toEqual([]);
  const capture = testInfo.outputPath("runtime-startup-refusal-terminal-confirmation.png");
  await page.screenshot({ path: capture, fullPage: true, animations: "disabled" });
  await testInfo.attach("runtime-startup-refusal-terminal-confirmation", { path: capture, contentType: "image/png" });
  await dialog.getByRole("button", { name: "Cancel" }).click();
  await expect(dialog).toBeHidden();
  expect(disables).toEqual([]);
});

test("Restart from the palette waits for a running switch, whose refusal still shows", async ({ page }) => {
  const { banner } = await openFailedSession(page);
  const refusal = Promise.withResolvers<void>();
  await page.route("**/api/sessions/*/acp/disable", async (r) => {
    await refusal.promise;
    return r.fulfill({
      status: 409,
      headers: { "AoE-Error-Code": "managed_resume_refused", "AoE-Managed-Resume-Cause": "previous_probe_failed" },
      body: "The terminal could not resume it.",
    });
  });
  const restarts: string[] = [];
  await page.route("**/api/sessions/*/acp/restart", (r) => {
    restarts.push(r.request().url());
    return r.fulfill({ json: {} });
  });
  await banner.getByRole("button", { name: "Use Terminal view" }).click();
  const dialog = page.getByTestId("switch-view-dialog");
  await dialog.getByTestId("switch-view-confirm").click();
  await expect(dialog.getByRole("button", { name: "Switching..." })).toBeVisible();

  const pickRestart = async () => {
    await pressShortcut(page, "ControlOrMeta+k");
    await page.getByPlaceholder("Search actions, sessions, settings…").fill("restart");
    await page.getByRole("option", { name: /Restart/ }).click();
  };
  await pickRestart();
  await expect(page.getByText("The open dialog is still working.")).toBeVisible();
  refusal.resolve();
  await expect(dialog.getByRole("button", { name: "Fresh" })).toBeVisible();
  await expect(dialog).toContainText("The terminal could not resume it.");
  expect(restarts).toEqual([]);

  await pickRestart();
  await expect(page.getByTestId("restart-session-dialog")).toBeVisible();
  await expect(dialog).toHaveCount(0);
});

test.describe("Retry", () => {
  const CHIP = "Explain this codebase";

  /** A Session that ran before, so only the Retry can put up the startup line. */
  async function retryFailedSession(page: Page) {
    const mock = await mockAcpSession(page, {
      agent: "claude",
      title: "story-startup-error-retry",
      acpSessionId: "acp-1",
      workerState: "absent",
      nativeAvailable: false,
      initialEvents: [{ AgentStartupError: { message: MESSAGE } }],
    });
    for (const path of ["spawn", "restart"])
      await page.route(`**/api/sessions/*/acp/${path}`, (r) => r.fulfill({ json: {} }));
    await page.route("**/api/sessions/*/acp/install-info", (r) =>
      r.fulfill({ json: { agent: "claude", display_name: "Claude", npm_installable: true, install_allowed: false } }),
    );
    await openStructuredSession(page, mock);
    const banner = page.getByTestId("startup-error-banner");
    const line = page.getByTestId("startup-wait-line");
    await expect(page.getByText(/isn't running\.$/)).toBeVisible();
    await expect(page.getByText(CHIP)).toHaveCount(0);

    await banner.getByRole("button", { name: "Retry" }).click();
    await expect(line).toContainText("Starting");
    await expect(banner).toHaveCount(0);
    await expect(page.getByText(/isn't running yet\.$/)).toBeVisible();
    await expect(page.getByText(CHIP)).toHaveCount(0);
    return { mock, banner, line };
  }

  for (const [label, message, changed] of [
    ["the same error", MESSAGE, "Same error as before."],
    [
      "a changed error",
      'Failed to start structured view agent "claude": capacity full',
      "It failed differently this time: capacity full",
    ],
  ]) {
    test(`brings the banner back for ${label}, saying how it compares`, async ({ page }) => {
      const { mock, banner, line } = await retryFailedSession(page);
      mock.pushEvents([{ AgentStartupError: { message } }]);
      await expect(banner.getByRole("heading", { name: "Claude still couldn't start" })).toBeVisible();
      await expect(banner.getByTestId("startup-error-banner-changed")).toHaveText(changed);
      await expect(line).toHaveCount(0);
      await expect(page.getByText(/isn't running\.$/)).toBeVisible();
      await expect(page.getByText(CHIP)).toHaveCount(0);
    });
  }
});
