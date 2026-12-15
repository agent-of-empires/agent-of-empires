// The state cards on a phone (#6872): each shows at the end of the transcript, clear of the floating header and above
// the composer, and its fix works from there. Each card's own rows are in container-gone.spec.ts,
// acp-composer-reason.spec.ts and acp-startup-error-screen.spec.ts.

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
  expect(box.y, "clear of the floating header").toBeGreaterThanOrEqual(headerEnd);
  expect(await page.evaluate(() => document.documentElement.scrollWidth - document.documentElement.clientWidth)).toBe(
    0,
  );
}

test("a gone container's card opens Recreate's confirmation", async ({ page }) => {
  const mock = await mockAcpSession(page, {
    title: "phone-container-gone",
    workerState: "absent",
    acpSessionId: "acp-1",
    sessionFields: { is_sandboxed: true, acp_agent: "claude" },
    initialEvents: [
      {
        AgentStartupError: {
          message: "This Session's sandbox container is gone.",
          cause: { kind: "container_missing" },
        },
      },
    ],
  });
  await page.route("**/api/sessions/*/acp/install-info", (r) =>
    r.fulfill({ json: { agent: "claude", display_name: "Claude", sandboxed: true } }),
  );
  await openStructuredSession(page, mock);
  const card = stateCard(page, "container-gone");
  await expectAtTranscriptEnd(page, card);
  await card.getByRole("button", { name: "Recreate container" }).tap();
  await expect(page.getByRole("dialog", { name: "Recreate container" })).toBeVisible();
});

test("a stopped Session's card starts it", async ({ page }) => {
  const mock = await mockAcpSession(page, {
    title: "phone-stopped",
    workerState: "absent",
    acpSessionId: "acp-1",
    sessionFields: { acp_agent: "claude" },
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
      initialEvents: [{ IncompatibleAgent: { detail: c.detail } }],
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

test("an adapter newer than this AoE: Use Terminal view asks before switching", async ({ page }) => {
  const mock = await mockAcpSession(page, {
    title: "phone-adapter",
    initialEvents: [
      {
        IncompatibleAgent: {
          detail: {
            kind: "unsupported_protocol_version",
            expected: "ProtocolVersion(1)",
            received: "ProtocolVersion(2)",
          },
        },
      },
    ],
  });
  await page.route("**/api/sessions/*/acp/terminal-check", (r) =>
    r.fulfill({ json: { context: "continues", reason: null, agent: "claude", container: null } }),
  );
  await page.route("**/api/sessions/*/acp/install-info", (r) =>
    r.fulfill({ json: { agent: "claude", display_name: "Claude", npm_installable: true, sandboxed: false } }),
  );
  await openStructuredSession(page, mock);
  const card = stateCard(page, "adapter");
  await card.getByRole("button", { name: "Use Terminal view" }).tap();
  await expect(page.getByTestId("switch-view-dialog")).toBeVisible();
});
