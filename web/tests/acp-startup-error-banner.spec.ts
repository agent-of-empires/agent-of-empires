// The Structured view startup error banner's actions, keyboard order and a Retry that fails again.

import type { Page } from "@playwright/test";

import { test, expect } from "./helpers/mockedTest";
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

for (const outcome of ["unavailable", "confirmed refusal"] as const) {
  test(`keeps the plugin's launch refusal without guessing an install while pending, then ${outcome}`, async ({
    page,
  }) => {
    const refused =
      "Plugin `acme.login`'s files are not the ones you approved. Run `aoe plugin update acme.login` where the Daemon runs.";
    const mock = await mockAcpSession(page, { agent: "claude", nativeAvailable: true });
    const requested = Promise.withResolvers<void>();
    const release = Promise.withResolvers<void>();
    await page.route("**/api/sessions/*/acp/install-info", async (route) => {
      requested.resolve();
      await release.promise;
      if (outcome === "unavailable") {
        await route.fulfill({ status: 503 });
        return;
      }
      await route.fulfill({
        json: {
          agent: "claude",
          display_name: "Claude",
          sandboxed: true,
          install_allowed: true,
          npm_installable: false,
          install_refused: refused,
          install_command: null,
          container_install_command: null,
        },
      });
    });
    await openStructuredSession(page, mock);
    await waitForComposerConnected(page);
    mock.setNativeState({ ready: false });
    mock.pushEvents([{ AgentStartupError: { message: `Failed to start structured view agent "claude": ${refused}` } }]);

    const banner = page.getByTestId("startup-error-banner");
    const status = banner.getByTestId("startup-error-banner-install-info");
    const assertNoConflictingAdvice = async () => {
      await expect(banner.getByTestId("startup-error-banner-command")).toHaveCount(0);
      await expect(banner.getByTestId("startup-error-banner-install")).toHaveCount(0);
      await expect(banner).not.toContainText(/doctor --fix|isn't signed in|refresh the Sandbox image/i);
      expect((await banner.textContent())?.split(refused)).toHaveLength(2);
    };
    try {
      await requested.promise;
      await expect(status).toHaveText("Checking how this connector is installed…");
      await expect(banner.getByTestId("startup-error-banner-cause")).toHaveText(refused);
      await assertNoConflictingAdvice();
    } finally {
      release.resolve();
    }

    if (outcome === "unavailable") {
      await expect(status).toHaveText("AoE couldn't check how this connector is installed.");
      await expect(banner.getByTestId("startup-error-banner-cause")).toHaveText(refused);
    } else {
      await expect(banner.getByTestId("startup-error-banner-refused")).toHaveText(`${refused} Then Retry.`);
      await expect(status).toHaveCount(0);
    }
    await assertNoConflictingAdvice();
  });
}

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
