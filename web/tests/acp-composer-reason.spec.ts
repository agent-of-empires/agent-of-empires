// The line under the phone composer that says what Send will do (#6872, slice A).
// Each state's sentence and the precedence are pinned in composerReason.test.ts.

import { devices, type Page } from "@playwright/test";

import { test, expect } from "./helpers/mockedTest";
import { mockAcpSession, openStructuredSession } from "./helpers/acpMock";

test.use({ ...devices["iPhone 13"] });

const STOPPED = "Claude Code is stopped: Send starts it, then sends.";
const composer = (page: Page) => page.locator("[data-session-composer]");

test("a stopped Session says Send starts it, and Send does", async ({ page }) => {
  const mock = await mockAcpSession(page, {
    title: "stopped",
    workerState: "absent",
    acpSessionId: "acp-1",
    sessionFields: { acp_agent: "claude" },
  });
  await openStructuredSession(page, mock);
  const line = page.getByTestId("composer-reason");
  await expect(line).toHaveText(STOPPED);

  await composer(page).locator("textarea").fill("pick up where we left off");
  const send = composer(page).getByRole("button", { name: /Queue message|Send/ });
  await expect(send).toHaveAttribute("title", STOPPED);
  // The line sits under the field, on screen, without widening the page.
  const [field, under] = [(await composer(page).locator("textarea").boundingBox())!, (await line.boundingBox())!];
  expect(under.y).toBeGreaterThan(field.y + field.height);
  expect(under.y + under.height).toBeLessThanOrEqual(page.viewportSize()!.height);
  expect(await page.evaluate(() => document.documentElement.scrollWidth - document.documentElement.clientWidth)).toBe(
    0,
  );

  await send.tap();
  await expect.poll(() => mock.promptBodies.map((b) => b.text)).toEqual(["pick up where we left off"]);
});

test("a read-only Daemon blocks Send and says why, where a send would otherwise start the Session", async ({
  page,
}) => {
  const mock = await mockAcpSession(page, {
    title: "read-only",
    about: { read_only: true },
    workerState: "absent",
    acpSessionId: "acp-1",
    sessionFields: { acp_agent: "claude" },
  });
  await openStructuredSession(page, mock);
  const field = composer(page).locator("textarea");
  const why = "This Daemon is read-only, so messages can't be sent.";
  await expect(field).toBeDisabled();
  await expect(field).toHaveAttribute("placeholder", why);
  await expect(composer(page).getByRole("button", { name: /Queue message|Send/ })).toHaveAttribute("title", why);
  await expect(composer(page).getByRole("button", { name: /Queue message|Send/ })).toBeDisabled();
  await expect(page.getByTestId("composer-reason")).toHaveCount(0);
});

test("a container that is gone blocks Send and shows no delayed-send line, though the Worker is down too", async ({
  page,
}) => {
  const mock = await mockAcpSession(page, {
    title: "gone",
    workerState: "absent",
    acpSessionId: "acp-1",
    sessionFields: { is_sandboxed: true, acp_agent: "claude" },
    initialEvents: [{ AgentStartupError: { message: "gone", cause: { kind: "container_missing" } } }],
  });
  await openStructuredSession(page, mock);
  const field = composer(page).locator("textarea");
  await expect(field).toBeDisabled();
  const blocked = (await field.getAttribute("placeholder"))!;
  await expect(composer(page).getByRole("button", { name: /Queue message|Send/ })).toHaveAttribute("title", blocked);
  await expect(page.getByTestId("composer-reason")).toHaveCount(0);
});
