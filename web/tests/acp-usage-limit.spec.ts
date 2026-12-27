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

test("the rate-limit handoff prefills the replacement composer without sending", async ({ page }) => {
  const mock = await mockAcpSession(page, {
    agent: "claude",
    rateLimitAutoResume: false,
    reducedState: { rate_limit: { status: "limited", resets_at: null, kind: "usage" } },
    initialEvents: [{ UserPromptSent: { text: "Prior conversation", prompt_id: "prior" } }],
  });
  await page.route("**/api/agents", (r) => r.fulfill({ json: [agent("claude"), agent("codex")] }));
  await page.route("**/api/acp/agents", (r) =>
    r.fulfill({
      json: [
        { name: "claude", description: "Claude", command: "claude-agent-acp" },
        { name: "codex", description: "Codex", command: "codex-acp" },
      ],
    }),
  );
  const switches: unknown[] = [];
  await page.route("**/api/sessions/*/acp/switch-agent", (r) => {
    switches.push(r.request().postDataJSON());
    return r.fulfill({
      json: { session_id: mock.sessionId, agent: "codex", before_seq: 41, switch_seq: 42, status: "switched" },
    });
  });
  const requested = Promise.withResolvers<string | null>();
  const release = Promise.withResolvers<void>();
  await page.route("**/api/sessions/*/acp/context-primer?*", async (r) => {
    requested.resolve(new URL(r.request().url()).searchParams.get("before_seq"));
    await release.promise;
    await r.fulfill({
      json: {
        primer: "user: Prior conversation",
        included_event_count: 1,
        included_turn_count: 1,
        truncated: false,
        max_chars: 4000,
        unprocessed_prompt: "Finish the task",
      },
    });
  });
  await openStructuredSession(page, mock);

  const composer = page.getByRole("textbox").last();
  await composer.evaluate((el) => el.setAttribute("data-test-old-composer", ""));
  await page.getByRole("button", { name: "Switch Agent", exact: true }).click();
  const dialog = page.getByTestId("switch-agent-modal");
  await dialog.getByRole("button", { name: "Continue in Codex" }).click();
  expect(await requested.promise).toBe("41");

  // The switch's clear boundary replaces the dock while the recap is still loading.
  mock.setSessionFields({ agent: "codex" });
  mock.pushEvents(["SessionCleared", { AgentSwitched: { from: "claude", to: "codex", reason: "rate_limited" } }]);
  mock.sendReducedState({ agent: "codex", rate_limit: null });
  await expect(page.locator("[data-test-old-composer]")).toHaveCount(0);
  await expect(dialog).toBeHidden();
  await expect(composer).toBeVisible();
  release.resolve();

  await expect(composer).toHaveValue(/CONTEXT HANDOFF[\s\S]*Prior conversation[\s\S]*Finish the task/);
  expect(switches).toEqual([{ target: "codex", reason: "rate_limited" }]);
  expect(mock.promptBodies).toEqual([]);
});
