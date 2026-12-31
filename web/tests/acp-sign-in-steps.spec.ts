// The composer's Not logged in label opens the Agent's sign-in steps.
import { test, expect } from "./helpers/mockedTest";
import { mockAcpSession, openStructuredSession } from "./helpers/acpMock";
import { copiedBy } from "./helpers/clipboard";

test.use({ permissions: ["clipboard-read", "clipboard-write"] });

test("the keyboard opens the steps, Copy takes the command, Open Terminal opens the host shell", async ({ page }) => {
  const mock = await mockAcpSession(page, {
    agent: "claude",
    title: "story-sign-in",
    initialEvents: [{ AuthStatusUpdated: { status: { kind: "none", label: "Not logged in" } } }],
  });
  const terminals: string[] = [];
  await page.route(/\/api\/sessions\/[^/]+\/(container-)?terminal\?/, (r) => {
    terminals.push(new URL(r.request().url()).pathname.split("/").pop()!);
    return r.fulfill({ json: {} });
  });
  const restarts: string[] = [];
  await page.route("**/api/sessions/*/restart", (r) => {
    restarts.push(r.request().method());
    return r.fulfill({ json: {} });
  });
  await openStructuredSession(page, mock);

  const label = page.getByRole("button", { name: "Not logged in" });
  await label.focus();
  await page.keyboard.press("Enter");
  const steps = page.getByRole("dialog", { name: /isn't signed in/ });
  await expect(steps).toBeVisible();
  // Named from the same Agent that picks the steps, not "the Agent".
  await expect(steps.getByRole("heading")).toHaveText("Claude Code isn't signed in");
  await page.keyboard.press("Escape");
  await expect(steps).toBeHidden();
  await expect(label).toBeFocused();
  await page.keyboard.press("Space");
  await expect(steps).toBeVisible();

  const command = await steps.getByTestId("sign-in-command").textContent();
  expect(command).toBe("claude auth login");
  expect(await copiedBy(page, () => steps.getByRole("button", { name: "Copy command" }).click())).toBe(command);

  await steps.getByRole("button", { name: "Open Terminal" }).click();
  await expect(steps).toBeHidden();
  await expect(page.locator('[data-testid^="pane-tab-terminal:"]')).toBeVisible();
  await expect.poll(() => terminals).toContain("terminal");
  expect(terminals).not.toContain("container-terminal");

  await label.click();
  await page
    .getByRole("dialog", { name: /isn't signed in/ })
    .getByRole("button", { name: "Restart Agent" })
    .click();
  await expect.poll(() => restarts).toEqual(["POST"]);
});

test("a message the signed-out Agent refuses opens the steps once, and typing goes on", async ({ page }) => {
  const status = { AuthStatusUpdated: { status: { kind: "none", label: "Not logged in" } } };
  const mock = await mockAcpSession(page, {
    agent: "claude",
    title: "story-sign-in-refused",
    acpSessionId: "acp-1",
    initialEvents: [{ UserPromptSent: { text: "Say hello", prompt_id: "p-1" } }, status],
  });
  await openStructuredSession(page, mock);
  const steps = page.getByRole("dialog", { name: "Claude Code isn't signed in" });
  const signedOut = page.getByRole("button", { name: "Not logged in" });
  const composer = page.locator("[data-session-composer] textarea");
  await expect(signedOut).toBeVisible();
  await composer.fill("next");
  await expect(steps).toHaveCount(0);

  mock.setNativeState({ ready: false });
  mock.pushEvents([
    { AgentStartupError: { message: "ACP connection failed: Authentication required" } },
    { AuthStatusUpdated: { status: null } },
  ]);
  await expect(signedOut).toHaveCount(0);
  mock.pushEvents([{ AcpSessionAssigned: { acp_session_id: "acp-1" } }, status]);
  await expect(signedOut).toBeVisible();
  await expect(steps).toHaveCount(0);

  // The current recovery receipt, not the retained session id, clears the startup error.
  mock.setNativeState({ ready: true });
  await expect(steps.getByTestId("sign-in-command")).toHaveText("claude auth login");
  await expect(composer).toBeFocused();
  await page.keyboard.type(" one");
  await expect(composer).toHaveValue("next one");

  await page.keyboard.press("Escape");
  await expect(steps).toHaveCount(0);
  mock.pushEvents([{ SessionNotice: { severity: "info", title: "Still here", description: null } }]);
  await expect(page.getByText("Still here").first()).toBeVisible();
  await expect(steps).toHaveCount(0);
  expect(mock.promptBodies).toEqual([]);
});

for (const [server, about] of [
  ["read-only", { read_only: true }],
  ["CityHall", { cityhall_mode: true }],
] as const) {
  test(`a ${server} server shows only the command`, async ({ page }) => {
    const mock = await mockAcpSession(page, {
      agent: "claude",
      title: "story-sign-in",
      about,
      initialEvents: [{ AuthStatusUpdated: { status: { kind: "none", label: "Not logged in" } } }],
    });
    await openStructuredSession(page, mock);
    await page.getByRole("button", { name: "Not logged in" }).click();
    const steps = page.getByRole("dialog", { name: /isn't signed in/ });
    await expect(steps.getByTestId("sign-in-command")).toHaveText("claude auth login");
    await expect(steps.getByRole("button")).toHaveText(["Copy command"]);
  });
}
