// Recovery actions for a Session paused by the Agent's usage limit.

import type { Locator, Page } from "@playwright/test";
import type { AcpAgentInfo } from "../src/lib/api";
import { test, expect, waitForResponseBody } from "./helpers/mockedTest";
import { mockAcpSession, openStructuredSession, waitForComposerConnected } from "./helpers/acpMock";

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
  await page.route(
    (url) => url.pathname === "/api/acp/agents" && url.searchParams.get("session_id") === mock.sessionId,
    (r) =>
      r.request().method() === "GET"
        ? r.fulfill({
            json: [{ name: "claude", display_name: "Claude Code", current: true, description: "", command: "claude" }],
          })
        : r.fallback(),
  );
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

async function openLimitedSessionWithTargets(page: Page, title: string, targets: AcpAgentInfo[], status = () => 200) {
  const mock = await mockAcpSession(page, {
    agent: "claude",
    title,
    rateLimitAutoResume: false,
    reducedState: { rate_limit: { status: "limited", resets_at: null, kind: "usage" } },
  });
  await page.route("**/api/agents", (r) => r.fulfill({ json: [agent("claude"), agent("codex")] }));
  await page.route(
    (url) => url.pathname === "/api/acp/agents" && url.searchParams.get("session_id") === mock.sessionId,
    (r) => (r.request().method() === "GET" ? r.fulfill({ status: status(), json: targets }) : r.fallback()),
  );
  await openStructuredSession(page, mock);
  const banner = page.getByTestId("usage-limit-banner");
  await expect(banner).toBeVisible();
  return banner.getByRole("button", { name: "Switch Agent", exact: true });
}

test("the usage-limit banner hides Switch Agent when only the current Agent is ready", async ({ page }) => {
  const switchAgent = await openLimitedSessionWithTargets(page, "story-switch-no-ready-alternative", [
    {
      name: "claude",
      display_name: "Claude Code",
      current: true,
      switch_ready: true,
      description: "",
      command: "claude",
    },
    { name: "codex", display_name: "Codex", current: false, switch_ready: false, description: "", command: "codex" },
  ]);
  // Wait through the target response's browser-side body consumption before asserting absence.
  await waitForResponseBody(page, "/api/acp/agents");
  await expect(switchAgent).toHaveCount(0);
});

test("the usage-limit banner distinguishes a failed target list from an empty list after reload", async ({ page }) => {
  let status = 500;
  const switchAgent = await openLimitedSessionWithTargets(page, "story-switch-list-failure", [], () => status);
  const banner = page.getByTestId("usage-limit-banner");
  const recovery = banner.getByText(
    "Couldn't list the other Agents, so Switch Agent isn't offered. Reload to try again.",
  );
  await expect(recovery).toBeVisible();
  await expect(switchAgent).toHaveCount(0);
  await expect(banner.getByRole("button", { name: "Try again", exact: true })).toBeVisible();

  status = 200;
  await page.reload();
  await expect(banner).toBeVisible();
  await waitForResponseBody(page, "/api/acp/agents");
  await expect(recovery).toHaveCount(0);
  await expect(switchAgent).toHaveCount(0);
});

test("the usage-limit banner offers a sole ready same-ID Agent replacement", async ({ page }) => {
  const switchAgent = await openLimitedSessionWithTargets(page, "story-switch-same-id-replacement", [
    {
      name: "claude",
      display_name: "Replacement Claude",
      current: false,
      switch_ready: true,
      description: "",
      command: "claude-replacement",
    },
  ]);
  await switchAgent.click();
  const dialog = page.getByTestId("switch-agent-modal");
  const replacement = dialog.getByRole("radio", { name: "Replacement Claude", exact: true });
  await expect(replacement).toBeVisible();
  await expect(replacement).toBeEnabled();
  await expect(replacement).toBeChecked();
  await expect(dialog.getByRole("button", { name: "Continue in Replacement Claude" })).toBeEnabled();
});

test("a wide window keeps 12px between a notice and the message box, and none for a dialog", async ({ page }) => {
  await page.setViewportSize({ width: 1280, height: 800 });
  const mock = await mockAcpSession(page, { agent: "claude", title: "story-notice-gap" });
  await page.route("**/api/agents", (r) => r.fulfill({ json: [agent("claude")] }));
  await page.route(
    (url) => url.pathname === "/api/acp/agents" && url.searchParams.get("session_id") === mock.sessionId,
    (r) =>
      r.request().method() === "GET"
        ? r.fulfill({
            json: [{ name: "claude", display_name: "Claude Code", current: true, description: "", command: "claude" }],
          })
        : r.fallback(),
  );
  await page.route("**/api/sessions/*/account-targets", (r) => r.fulfill({ json: { targets: ["claude-b"] } }));
  await openStructuredSession(page, mock);
  await waitForComposerConnected(page);
  const composer = page.locator("[id^='conversation-composer-']");
  const gapBelow = async (above: Locator) => {
    const [a, b] = [(await above.boundingBox())!, (await composer.boundingBox())!];
    return Math.round(b.y - a.y - a.height);
  };
  const conversation = page.getByTestId("acp-viewport");
  expect(await gapBelow(conversation)).toBe(0);

  await page.getByTestId("sidebar-session-row").first().click({ button: "right" });
  await page.getByTestId("sidebar-context-menu-more").click();
  await page.getByTestId("sidebar-context-menu-switch-account").click();
  const dialog = page.getByTestId("switch-account-modal");
  await expect(dialog).toBeVisible();
  expect(await gapBelow(conversation)).toBe(0);
  await dialog.getByRole("button", { name: "Cancel" }).click();
  await expect(dialog).toBeHidden();

  mock.setRateLimit({ status: "limited", resets_at: null, kind: "usage" });
  const notice = page.getByTestId("usage-limit-banner");
  await expect(notice).toBeVisible();
  await expect.poll(() => gapBelow(notice)).toBe(12);

  await page.setViewportSize({ width: 390, height: 844 });
  await waitForComposerConnected(page);
  await expect(notice).toBeVisible();
  await expect.poll(() => gapBelow(notice)).toBe(0);
});
