// The line under the phone composer that says what Send will do (#6872, slice A).
// Each state's sentence and the precedence are pinned in sessionState.test.ts.

import { devices, type Page } from "@playwright/test";

import { test, expect } from "./helpers/mockedTest";
import { mockAcpSession, openStructuredSession, stopped } from "./helpers/acpMock";

test.use({ ...devices["iPhone 13"] });

const STOPPED = "Fake Agent is stopped: Send starts it, then sends.";
const DAEMON_DOWN =
  "Can't reach the Daemon right now. If a message doesn't go through, it will be marked in the transcript.";
const composer = (page: Page) => page.locator("[data-session-composer]");

test("a stopped Session says Send starts it, and Send does", async ({ page }) => {
  const mock = await mockAcpSession(page, {
    title: "stopped",
    nativeAvailable: false,
    promptWakeEligible: true,
    workerState: "absent",
    acpSessionId: "acp-1",
    sessionFields: { acp_agent: "fake-agent" },
  });
  await openStructuredSession(page, mock);
  const line = page.getByTestId("composer-reason");
  await expect(line).toHaveText(STOPPED);

  await composer(page).locator("textarea").fill("pick up where we left off");
  const send = composer(page).getByRole("button", { name: STOPPED });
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
    sessionFields: { acp_agent: "fake-agent" },
  });
  await openStructuredSession(page, mock);
  const field = composer(page).locator("textarea");
  const why = "This Daemon is read-only, so messages can't be sent.";
  await expect(field).toBeDisabled();
  await expect(field).toHaveAttribute("placeholder", why);
  const send = composer(page).getByRole("button", { name: why });
  await expect(send).toHaveAttribute("title", why);
  await expect(send).toBeDisabled();
  await expect(page.getByTestId("composer-reason")).toHaveCount(0);
});

test("a container that is gone blocks Send and shows no delayed-send line, though the Worker is down too", async ({
  page,
}) => {
  const mock = await mockAcpSession(page, {
    title: "gone",
    nativeAvailable: false,
    workerState: "absent",
    acpSessionId: "acp-1",
    sessionFields: { is_sandboxed: true, acp_agent: "fake-agent" },
    initialEvents: [{ AgentStartupError: { message: "gone", cause: { kind: "container_missing" } } }],
  });
  await openStructuredSession(page, mock);
  const field = composer(page).locator("textarea");
  await expect(field).toBeDisabled();
  const blocked = (await field.getAttribute("placeholder"))!;
  await expect(composer(page).getByRole("button", { name: blocked })).toHaveAttribute("title", blocked);
  await expect(page.getByTestId("composer-reason")).toHaveCount(0);
});

test("a rate-limit park shows no line, though its Worker is gone: Send tries again now", async ({ page }) => {
  const mock = await mockAcpSession(page, {
    title: "parked",
    nativeAvailable: false,
    promptWakeEligible: true,
    reducedState: { rate_limit_park: "armed" },
    workerState: "absent",
    acpSessionId: "acp-1",
    sessionFields: { acp_agent: "fake-agent" },
    initialEvents: [{ Stopped: { reason: "rate_limited" } }],
  });
  await openStructuredSession(page, mock);
  // Named as a plain send: a parked Session isn't read as stopped.
  await expect(composer(page).getByRole("button", { name: "Send message" })).toBeVisible();
  await expect(page.getByTestId("composer-reason")).toHaveCount(0);
  await composer(page).locator("textarea").fill("try again");
  await composer(page).getByRole("button", { name: "Send message" }).tap();
  await expect.poll(() => mock.promptBodies.map((b) => b.text)).toEqual(["try again"]);
});

test("a running Worker never assigned an Agent session names Send by the wait", async ({ page }) => {
  const mock = await mockAcpSession(page, {
    title: "new",
    unassigned: true,
    nativeAvailable: false,
    promptWakeEligible: true,
    sessionFields: { acp_agent: "fake-agent" },
  });
  await openStructuredSession(page, mock);
  const waiting = "Sends when Fake Agent is ready.";
  await expect(page.getByTestId("composer-reason")).toHaveText(waiting);
  await expect(composer(page).getByRole("button", { name: waiting })).toBeVisible();
});

test("with the Daemon unreachable, Send says a failed message is marked, and the Stopped card promises no send", async ({
  page,
}) => {
  const mock = await mockAcpSession(page, {
    title: "unreachable",
    nativeAvailable: false,
    promptWakeEligible: true,
    workerState: "absent",
    acpSessionId: "acp-1",
    sessionFields: { acp_agent: "fake-agent" },
    initialEvents: [stopped("user_stopped")],
  });
  await openStructuredSession(page, mock);
  await expect(page.getByTestId("composer-reason")).toHaveText(STOPPED);
  const card = page.locator('[data-testid="state-card"][data-state="stopped"]');
  await expect(card).toContainText("Send a message to start it again");
  // The list poller marks the Daemon unreachable when its read fails.
  await page.route(/\/api\/sessions(\?.*)?$/, (r) => r.fulfill({ status: 503, body: "" }));
  await expect(page.getByTestId("composer-reason")).toHaveText(DAEMON_DOWN, { timeout: 15_000 });
  await expect(card).toBeVisible();
  await expect(card).not.toContainText("Send a message");

  await composer(page).locator("textarea").fill("pick up where we left off");
  const send = composer(page).getByRole("button", { name: DAEMON_DOWN });
  await expect(send).toHaveAttribute("title", DAEMON_DOWN);
  await expect(send).toBeEnabled();
});
