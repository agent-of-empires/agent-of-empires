// A Session paused by the Agent's usage limit: switching its account from the banner.

import { test, expect } from "./helpers/mockedTest";
import { mockAcpSession, openStructuredSession } from "./helpers/acpMock";

const agent = (name: string) => ({
  name,
  kind: "builtin",
  binary: name,
  host_only: false,
  installed: true,
  install_hint: "",
  acp_capable: true,
  acp_installed: true,
  display_name: { claude: "Claude Code", codex: "Codex" }[name] ?? name,
});

test("a limited Session switches account in the background and reports a refusal", async ({ page }) => {
  const resetsAt = new Date(Date.now() + 2 * 3600_000 + 30_000).toISOString();
  const mock = await mockAcpSession(page, {
    agent: "claude",
    title: "story-switch-account",
    rateLimitAutoResume: false,
    reducedState: {
      rate_limit: { status: "limited", resets_at: resetsAt, kind: "usage" },
      auth_status: { kind: "account", label: "Claude Max", account: { email: "me@example.com", plan: "Max" } },
    },
  });
  await page.route("**/api/agents", (r) => r.fulfill({ json: [agent("claude")] }));
  await page.route("**/api/sessions/*/account-targets", (r) => r.fulfill({ json: { targets: ["claude-b"] } }));
  const restarts: unknown[] = [];
  let release!: () => void;
  const held = new Promise<void>((resolve) => (release = resolve));
  await page.route("**/api/sessions/*/restart", async (r) => {
    restarts.push(r.request().postDataJSON());
    await held;
    await r.fulfill({
      status: 409,
      json: { error: "account_swap_unavailable", message: "Cannot switch to 'claude-b'. Nothing changed." },
    });
  });
  await openStructuredSession(page, mock);

  await page.getByTestId("usage-limit-switch-account").click();
  const dialog = page.getByTestId("switch-account-modal");
  await expect(dialog).toContainText("copied into the other account's store");
  await expect(dialog).toContainText("uncached on the new account");
  await expect(dialog).toContainText("Claude Max");
  await expect(dialog).not.toContainText("me@example.com");

  await dialog.getByTestId("switch-account-confirm").click();

  // The restart is still in flight: no overlay, an inline status, and the page takes input.
  await expect(dialog).toBeHidden();
  await expect(page.getByTestId("usage-limit-failover")).toHaveText("Switching to claude-b…");
  await expect(page.getByTestId("usage-limit-switch-account")).toBeHidden();
  const composer = page.getByRole("textbox").last();
  await composer.fill("still typing");
  await expect(composer).toHaveValue("still typing");

  release();
  await expect(page.getByTestId("error-line")).toContainText("Cannot switch to 'claude-b'. Nothing changed.");
  await expect(page.getByTestId("usage-limit-failover")).toBeHidden();
  await expect(page.getByTestId("usage-limit-switch-account")).toBeVisible();
  expect(restarts).toEqual([{ tool: "claude-b", require_account_carry: true }]);
});
