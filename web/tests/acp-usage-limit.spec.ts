// A Session paused by the Agent's usage limit: switching its account from the banner.

import type { Locator } from "@playwright/test";
import { test, expect, publishedRequests } from "./helpers/mockedTest";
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

for (const fault of ["quiet timeout", 502, 503, 504] as const) {
  const label = typeof fault === "number" ? `HTTP ${fault}` : fault;
  test(`Switch Agent refreshes before reporting an uncertain outcome (${label})`, async ({ page }, testInfo) => {
    const mock = await mockAcpSession(page, { agent: "claude", title: "unknown-agent-switch" });
    const quiet = fault === "quiet timeout";
    await page.addInitScript((quiet) => {
      const schedule = window.setTimeout.bind(window);
      window.setTimeout = ((fn: TimerHandler, delay?: number, ...args: unknown[]) => {
        // Keep the list poll out of the readback window, and shorten only the injected quiet timeout.
        const scaled = quiet && delay === 1_800_000 ? 1_200 : quiet && delay === 300_000 ? 200 : delay;
        return schedule(fn, scaled === 3_000 ? 60_000 : scaled, ...args);
      }) as typeof window.setTimeout;
    }, quiet);
    await page.route("**/api/agents", (r) => r.fulfill({ json: [agent("claude"), agent("codex")] }));
    await page.route("**/api/acp/agents*", (r) =>
      r.fulfill({ json: ["claude", "codex"].map((name) => ({ name, description: name, command: name })) }),
    );
    const path = `/api/sessions/${mock.sessionId}/acp/switch-agent`;
    const releasePost = Promise.withResolvers<void>();
    const releaseRead = Promise.withResolvers<void>();
    const refresh = Promise.withResolvers<void>();
    const bodies: unknown[] = [];
    const lookups: string[] = [];
    let key: string | undefined;
    await page.route("**/api/preparations/*", (r) => {
      lookups.push(new URL(r.request().url()).pathname);
      return r.fulfill({ status: 404 });
    });
    await page.route(`**${path}`, async (r) => {
      expect(r.request().method()).toBe("POST");
      key = r.request().headers()["aoe-preparation-key"];
      bodies.push(r.request().postDataJSON());
      if (!quiet) {
        return r.fulfill({ status: fault, contentType: "text/html", body: `<h1>${label}</h1>` });
      }
      await releasePost.promise;
      await r.abort().catch(() => {});
    });
    await page.route("**/api/sessions?state=untrashed", async (r) => {
      if (bodies.length && r.request().method() === "GET") {
        refresh.resolve();
        await releaseRead.promise;
      }
      await r.fallback();
    });
    try {
      await openStructuredSession(page, mock);
      await waitForComposerConnected(page);
      await page.getByTestId("sidebar-session-row").first().click({ button: "right" });
      await page.getByTestId("sidebar-context-menu-more").click();
      await page.getByTestId("sidebar-context-menu-switch-agent").click();
      const dialog = page.getByTestId("switch-agent-modal");
      await dialog.getByRole("button", { name: "Switch to Codex" }).click();
      await expect(dialog.getByRole("status")).toHaveText("Refreshing Session...");
      await expect(dialog.getByRole("button", { name: "Close", exact: true })).toBeDisabled();
      await refresh.promise;
      await expect(dialog.getByRole("alert")).toHaveCount(0);
      mock.setSessionFields({ title: "refreshed-agent-switch" });
      releaseRead.resolve();
      await expect(dialog.getByRole("alert")).toContainText("check which Agent is running in the refreshed Session");
      await expect(page.getByTestId("sidebar-session-row").first()).toContainText("refreshed-agent-switch");
      await expect(dialog.getByRole("button", { name: "Switch to Codex" })).toHaveCount(0);
      expect(bodies).toEqual([{ target: "codex", reason: "manual" }]);
      expect(key).toBeTruthy();
      if (quiet) {
        expect(lookups.length).toBeGreaterThan(0);
        expect(lookups.every((p) => p === `/api/preparations/${encodeURIComponent(key!)}`)).toBe(true);
      }
      expect(await publishedRequests(page, `/api/sessions/${mock.sessionId}/acp/context-primer`, "GET")).toHaveLength(
        0,
      );
      if (quiet) {
        await dialog.screenshot({ path: testInfo.outputPath("switch-agent-unknown.png"), animations: "disabled" });
      }
      await dialog.getByRole("button", { name: "Close", exact: true }).click();
      await expect(dialog).toBeHidden();
      expect(await publishedRequests(page, path, "POST")).toHaveLength(1);
    } finally {
      releaseRead.resolve();
      releasePost.resolve();
    }
  });
}

test("a wide window keeps 12px between a notice and the message box, and none for a dialog", async ({ page }) => {
  await page.setViewportSize({ width: 1280, height: 800 });
  const mock = await mockAcpSession(page, { agent: "claude", title: "story-notice-gap" });
  await page.route("**/api/agents", (r) => r.fulfill({ json: [agent("claude")] }));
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
