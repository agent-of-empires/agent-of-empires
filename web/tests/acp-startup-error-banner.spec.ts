// The Structured view startup error banner's actions, keyboard order and a Retry that fails again.

import type { Page } from "@playwright/test";

import { test, expect } from "./helpers/mockedTest";
import { mockAcpSession, openStructuredSession } from "./helpers/acpMock";
import { FAKE_AGENT_PROFILE } from "../src/lib/__tests__/agentProfileFixtures";

const MESSAGE =
  'Failed to start structured view agent "claude": acp client error: agent spawn failed: runner closed before Hello';

/** A Structured view Session whose agent failed to start, with install from the dashboard off. */
async function openFailedSession(page: Page) {
  const mock = await mockAcpSession(page, {
    title: "story-startup-error",
    initialEvents: [{ AgentStartupError: { message: MESSAGE } }],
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
  const banner = page.getByTestId("startup-error-banner");
  await expect(banner.getByRole("heading", { name: "Claude couldn't start in Structured view" })).toBeVisible();
  await expect(banner.getByTestId("startup-error-banner-command")).toBeVisible();
  return { banner, disables };
}

test("Use Terminal view confirms through the switch-view dialog, in keyboard order", async ({ page }) => {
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
  await dialog.getByRole("button", { name: "Cancel" }).click();
  await expect(dialog).toBeHidden();
  expect(disables).toEqual([]);
});

test("a startup hint declared on the profile of an agent no code names, ignoring case", async ({ page }) => {
  const mock = await mockAcpSession(page, {
    title: "story-startup-hint",
    sessionFields: { tool: "fake-agent", agent_profile: FAKE_AGENT_PROFILE },
    initialEvents: [{ AgentStartupError: { message: "agent spawn failed: the Fake Agent Exploded" } }],
  });
  await openStructuredSession(page, mock);
  const banner = page.getByTestId("startup-error-banner");
  await expect(banner).toContainText("The fake agent exploded Defuse it.");
  await expect(banner.getByRole("link", { name: "the troubleshooting guide" })).toHaveAttribute(
    "href",
    "https://example.com/defuse",
  );
  await expect(banner).not.toContainText("Claude");
});

test.describe("Retry", () => {
  const CHIP = "Explain this codebase";

  /** A Session that ran before, so only the Retry can put up the startup line. */
  async function retryFailedSession(page: Page) {
    const mock = await mockAcpSession(page, {
      title: "story-startup-error-retry",
      acpSessionId: "acp-1",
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
