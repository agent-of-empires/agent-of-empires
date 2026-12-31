// The state cards on a phone (#6872): each shows at the end of the transcript, clear of the header and above
// the composer, and its fix works from there. Each card's own rows are in AdapterCard.test.tsx and StateCard.test.tsx.

import { devices, type Locator, type Page } from "@playwright/test";

import { test, expect } from "./helpers/mockedTest";
import { mockAcpSession, openStructuredSession, stopped } from "./helpers/acpMock";

test.use({ ...devices["iPhone 13"] });

const stateCard = (page: Page, state: string) =>
  page.getByTestId("acp-viewport").locator(`[data-testid="state-card"][data-state="${state}"]`);

async function expectAtTranscriptEnd(page: Page, card: Locator) {
  await expect(card).toBeVisible();
  expect(
    await card.evaluate((el) => el.closest("[data-phone-transcript]")?.lastElementChild?.contains(el) ?? false),
    "the card is the transcript's last item",
  ).toBe(true);
  const box = (await card.boundingBox())!;
  const header = (await page.locator("header").first().boundingBox())!;
  const composer = (await page.locator("[data-session-composer]").boundingBox())!;
  const headerEnd = header.y + header.height;
  expect(box.y + box.height, "above the composer").toBeLessThanOrEqual(composer.y);
  expect(box.y, "below the header").toBeGreaterThanOrEqual(headerEnd);
  expect(await page.evaluate(() => document.documentElement.scrollWidth - document.documentElement.clientWidth)).toBe(
    0,
  );
}

test("a stopped Session's card starts it", async ({ page }) => {
  const mock = await mockAcpSession(page, {
    title: "phone-stopped",
    nativeAvailable: false,
    workerState: "absent",
    acpSessionId: "acp-1",
    sessionFields: { acp_agent: "fake-agent" },
    initialEvents: [stopped("user_stopped")],
  });
  const spawns: string[] = [];
  await page.route("**/api/sessions/*/acp/spawn", (r) => {
    spawns.push(r.request().method());
    return r.fulfill({ json: {} });
  });
  await openStructuredSession(page, mock);
  const card = stateCard(page, "stopped");
  await expectAtTranscriptEnd(page, card);
  await card.getByRole("button", { name: "Start" }).tap();
  await expect.poll(() => spawns).toEqual(["POST"]);
});

test("a stopped host Session's card says sandbox.required keeps it stopped, until the config changes", async ({
  page,
}) => {
  const mock = await mockAcpSession(page, {
    title: "phone-host-refused",
    nativeAvailable: false,
    promptWakeEligible: true,
    workerState: "absent",
    acpSessionId: "acp-1",
    sessionFields: { acp_agent: "fake-agent", is_sandboxed: false },
    initialEvents: [stopped("user_stopped")],
  });
  let required = true;
  await page.route(/\/api\/settings(\?|$)/, (r) => r.fulfill({ json: { sandbox: { required } } }));
  await openStructuredSession(page, mock);
  const card = stateCard(page, "stopped");
  await expectAtTranscriptEnd(page, card);
  await expect(card).toContainText("sandbox.required is on");
  await expect(card.getByRole("button", { name: "Start" })).toHaveCount(0);
  await expect(page.getByTestId("composer-reason")).toContainText("sandbox.required is on");

  const refocus = () => page.evaluate(() => window.dispatchEvent(new Event("focus")));
  required = false;
  await refocus();
  await card.getByRole("button", { name: "Start" }).focus();

  // Start goes away with the focus, which stays in the conversation.
  required = true;
  await refocus();
  await expect(card.getByRole("button", { name: "Start" })).toHaveCount(0);
  await expect(page.getByTestId("acp-viewport")).toBeFocused();
});

test("a Start refused after the card left still says so when the card comes back", async ({ page }) => {
  // Mutable: the sessions poll reads it each time, as the Daemon reports the Worker starting and then gone again.
  const fields: Record<string, unknown> = { acp_agent: "fake-agent", acp_worker_state: "absent" };
  const mock = await mockAcpSession(page, {
    title: "phone-start-refused",
    nativeAvailable: false,
    acpSessionId: "acp-1",
    sessionFields: fields,
    initialEvents: [stopped("user_stopped")],
  });
  let refuse: () => void = () => {};
  const spawned = new Promise<void>((started) =>
    page.route("**/api/sessions/*/acp/spawn", async (r) => {
      started();
      await new Promise<void>((go) => (refuse = go));
      await r.fulfill({
        status: 409,
        json: { error: "teardown_pending", message: "The previous Worker is still shutting down." },
      });
    }),
  );
  await openStructuredSession(page, mock);
  const card = stateCard(page, "stopped");
  await card.getByRole("button", { name: "Start" }).tap();
  await spawned;
  fields.acp_worker_state = "resuming";
  await expect(card, "starting removes the card").toHaveCount(0, { timeout: 10_000 });
  refuse();
  fields.acp_worker_state = "absent";
  await expect(card).toBeVisible({ timeout: 10_000 });
  const failed = page.getByTestId("start-failed");
  await expect(failed).toHaveText("Start failed: Server returned 409. The previous Worker is still shutting down.");
  expect((await failed.boundingBox())!.y, "above the card").toBeLessThan((await card.boundingBox())!.y);
});

const ADAPTER_CASES = [
  {
    name: "an adapter the web dashboard may update",
    detail: {
      kind: "incompatible_agent_version",
      package_name: "@agentclientprotocol/claude-agent-acp",
      installed: "0.55.0",
      required: "0.82.0",
      install_command: "npm install -g @agentclientprotocol/claude-agent-acp@latest",
      auto_install: true,
    },
    info: { install_allowed: true, install_blocked: null },
    buttons: ["Update & restart", "Copy update command"],
  },
  {
    name: "an adapter newer than this AoE",
    detail: { kind: "unsupported_protocol_version", expected: "ProtocolVersion(1)", received: "ProtocolVersion(2)" },
    info: {},
    buttons: ["Use Terminal view", "Copy update command"],
  },
] as const;

for (const c of ADAPTER_CASES) {
  test(`${c.name}: its card shows its title and two actions on arrival, with the steps behind Details`, async ({
    page,
  }) => {
    const mock = await mockAcpSession(page, {
      title: "phone-adapter",
      nativeAvailable: false,
      // The Daemon follows every compatibility refusal with a startup error (publish_rejection).
      initialEvents: [
        { IncompatibleAgent: { detail: c.detail } },
        { AgentStartupError: { message: "adapter refused" } },
      ],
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
          sandboxed: false,
          install_allowed: false,
          install_blocked: "setting_off",
          ...c.info,
        },
      }),
    );
    await page.route("**/api/system/update-status", (r) =>
      r.fulfill({ json: { update_command: "aoe update", update_check_mode: "notify", current_version: "1.0.0" } }),
    );
    await openStructuredSession(page, mock);
    const card = stateCard(page, "adapter");
    const actions = c.buttons.map((name) => card.getByRole("button", { name }));
    await expect(actions[1]).toBeVisible();
    // Nothing scrolls first: the title and both actions sit between the header and the composer as the card arrives.
    await expectAtTranscriptEnd(page, card);
    await expect(page.getByTestId("startup-error-banner")).toHaveCount(0);
    const header = (await page.locator("header").first().boundingBox())!;
    const composer = (await page.locator("[data-session-composer]").boundingBox())!;
    for (const part of [card.getByRole("heading"), ...actions]) {
      const box = (await part.boundingBox())!;
      expect(box.y, "under the header").toBeGreaterThanOrEqual(header.y + header.height);
      expect(box.y + box.height, "above the composer").toBeLessThanOrEqual(composer.y);
    }
    const [first, second] = await Promise.all(actions.map(async (a) => (await a.boundingBox())!));
    expect(Math.abs(first.y - second.y), "both actions share one row").toBeLessThan(1);

    await card.getByRole("button", { name: "Details" }).tap();
    const lastStep = card.getByTestId("startup-error-step-2");
    await lastStep.scrollIntoViewIfNeeded();
    await expect(lastStep).toBeInViewport();
  });
}
