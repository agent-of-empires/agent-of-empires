// The adapter compatibility card at the end of the transcript: the setting unlocks Update on focus, the update while it
// runs and when it fails, the phone layout with Recreate container behind Details, and a newer adapter's update-AoE
// steps with Use Terminal view. The card's arrival on a phone is in acp-state-cards-phone.spec.ts.

import type { Page } from "@playwright/test";

import { test, expect } from "./helpers/mockedTest";
import { mockAcpSession, openStructuredSession } from "./helpers/acpMock";

const IN_CONTAINER = "podman exec aoe-sandbox-story-ad npm install -g @agentclientprotocol/claude-agent-acp@latest";

/** A sandboxed Session refused for an old adapter; `allow` is what install-info reports next. */
async function openRefusedSession(page: Page, allow = false) {
  const mock = await mockAcpSession(page, {
    title: "story-adapter-out-of-date",
    sessionFields: { is_sandboxed: true },
    initialEvents: [
      {
        IncompatibleAgent: {
          detail: {
            kind: "incompatible_agent_version",
            package_name: "@agentclientprotocol/claude-agent-acp",
            installed: "0.55.0",
            required: "0.82.0",
            install_command: "npm install -g @agentclientprotocol/claude-agent-acp@latest",
            auto_install: true,
          },
        },
      },
      // The Daemon follows every compatibility refusal with a startup error (publish_rejection).
      { AgentStartupError: { message: "claude-agent-acp 0.55.0 is older than the 0.82.0 this aoe needs" } },
    ],
  });
  const settings = { allow };
  await page.route("**/api/sessions/*/acp/install-info", (r) =>
    r.fulfill({
      json: {
        agent: "claude",
        display_name: "Claude",
        install_command: "npm install -g @agentclientprotocol/claude-agent-acp@latest",
        npm_installable: true,
        install_allowed: settings.allow,
        install_blocked: settings.allow ? null : "setting_off",
        sandboxed: true,
        container_install_command: IN_CONTAINER,
      },
    }),
  );
  await openStructuredSession(page, mock);
  const screen = page.getByTestId("acp-viewport").getByTestId("startup-error-screen");
  await expect(screen.getByRole("heading", { name: "Claude needs an update in this sandbox" })).toBeVisible();
  return { screen, settings };
}

/** Copy reads as a button: a border and a fill, not bare text. */
async function expectCopyIsAButton(screen: ReturnType<Page["getByTestId"]>) {
  const copy = screen.getByRole("button", { name: "Copy", exact: true });
  const style = await copy.evaluate((el) => {
    const s = getComputedStyle(el);
    return { border: parseFloat(s.borderTopWidth), fill: s.backgroundColor };
  });
  expect(style.border).toBeGreaterThan(0);
  expect(style.fill).not.toBe("rgba(0, 0, 0, 0)");
}

async function expectNoSidewaysScroll(page: Page) {
  const overflow = await page.evaluate(
    () => document.documentElement.scrollWidth - document.documentElement.clientWidth,
  );
  expect(overflow).toBeLessThanOrEqual(0);
}

/** Holds install-agent until `answer` is called with npm's result. */
async function holdInstall(page: Page) {
  let answer: (body: object) => void = () => {};
  const answered = new Promise<object>((r) => (answer = r));
  let started = false;
  await page.route("**/api/sessions/*/acp/install-agent", async (r) => {
    started = true;
    await r.fulfill({ json: await answered });
  });
  return { answer, started: () => started };
}

const NPM_FAILED = {
  session_id: "s",
  package: "@agentclientprotocol/claude-agent-acp@latest",
  success: false,
  exit_code: 1,
  stdout: "",
  stderr: "npm ERR! code EACCES",
  recovered_sessions: 0,
};

for (const viewport of [
  { label: "desktop", width: 1280, height: 800 },
  { label: "375px", width: 375, height: 812 },
]) {
  test.describe(`the update at ${viewport.label}`, () => {
    test.use({ viewport: { width: viewport.width, height: viewport.height } });

    test("while it runs only the update shows, and a failure gets its own card", async ({ page }) => {
      const { screen } = await openRefusedSession(page, true);
      const install = await holdInstall(page);
      await screen.getByRole("button", { name: "Update & restart" }).click();
      await expect.poll(install.started).toBe(true);
      await screen.getByRole("button", { name: "Details" }).click();

      await expect(screen.getByRole("button", { name: "Updating…" })).toBeDisabled();
      await expect(screen.getByRole("button", { name: "Check again" })).toBeDisabled();
      await expect(screen.getByTestId("startup-error-step-2")).toHaveText(
        "2Updating inside the containerClaude restarts when it's done.",
      );
      await expect(screen.getByTestId("startup-error-install-command")).toHaveCount(0);
      await expect(screen.getByText(/then Check again/)).toHaveCount(0);
      await expectNoSidewaysScroll(page);

      install.answer(NPM_FAILED);
      await expect(screen.getByRole("heading", { name: "Claude couldn't be updated in this sandbox" })).toBeVisible();
      await expect(screen.getByText("Update failed")).toBeVisible();
      await expect(screen.getByTestId("startup-error-version")).toHaveText("npm exited with code 1");
      await expect(screen.getByTestId("startup-error-steps")).toHaveCount(0);
      const retry = screen.getByRole("button", { name: "Try again" });
      await expect(retry).toBeEnabled();
      await expect(screen.getByRole("button", { name: "Copy update command" })).toBeVisible();
      // Details stays open across the failure, with the command and npm's output in it.
      const command = screen.getByTestId("startup-error-install-command");
      await expect(command).toHaveText(IN_CONTAINER);
      await command.scrollIntoViewIfNeeded();
      await expect(command).toBeInViewport({ ratio: 1 });
      await expectCopyIsAButton(screen);
      await expect(screen.getByTestId("startup-error-install-output")).toHaveText("npm ERR! code EACCES");
      await expectNoSidewaysScroll(page);
    });
  });
}

test("a focused Recreate container that a late update answer moves under Details leaves focus on Details", async ({
  page,
}) => {
  const mock = await mockAcpSession(page, {
    title: "story-adapter-newer-sandboxed",
    sessionFields: { is_sandboxed: true },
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
      { AgentStartupError: { message: "the adapter speaks ACP protocol 2; this aoe speaks 1" } },
    ],
  });
  let answerUpdate = () => {};
  const updateAsked = new Promise<void>((resolve) => (answerUpdate = resolve));
  await page.route("**/api/system/update-status", async (r) => {
    await updateAsked;
    await r.fulfill({ json: { update_command: "aoe update" } });
  });
  await page.route("**/api/sessions/*/acp/install-info", (r) =>
    r.fulfill({
      json: {
        agent: "claude",
        display_name: "Claude",
        install_command: "npm install -g @agentclientprotocol/claude-agent-acp@latest",
        npm_installable: true,
        install_allowed: false,
        install_blocked: "setting_off",
        sandboxed: true,
        container_install_command: IN_CONTAINER,
      },
    }),
  );
  await openStructuredSession(page, mock);
  const screen = page.getByTestId("acp-viewport").getByTestId("startup-error-screen");
  // Until the update status answers, Recreate container is one of the row's actions.
  const recreate = screen.getByTestId("startup-error-recreate-container");
  await recreate.focus();
  await expect(recreate).toBeFocused();
  answerUpdate();
  await expect(screen.getByTestId("startup-error-copy-command")).toBeVisible();
  await expect(recreate).toHaveCount(0);
  await expect(screen.getByTestId("startup-error-details")).toBeFocused();
});

test("turning the setting on unlocks Update when the page regains focus", async ({ page }) => {
  const { screen, settings } = await openRefusedSession(page);
  const update = screen.getByRole("button", { name: "Update & restart" });
  await expect(update).toBeDisabled();
  await expect(update).toHaveAccessibleDescription(/Allow installs from the Web dashboard/);

  settings.allow = true;
  await page.evaluate(() => window.dispatchEvent(new Event("focus")));
  await expect(update).toBeEnabled();
  await expect(screen.getByTestId("startup-error-allow-hint")).toHaveCount(0);
  await screen.getByRole("button", { name: "Details" }).click();
  await expect(screen.getByTestId("startup-error-step-1")).toHaveText("✓Installs from the Web dashboard are allowed");
  await expect(screen.getByRole("button", { name: "Recreate container" })).toBeVisible();
});

test.describe("at 375px", () => {
  test.use({ viewport: { width: 375, height: 812 } });

  test("the two actions share a row, and the command in Details wraps inside its block", async ({ page }) => {
    const { screen } = await openRefusedSession(page);
    const update = screen.getByRole("button", { name: "Update & restart" });
    const copy = screen.getByRole("button", { name: "Copy update command" });
    const updateBox = (await update.boundingBox())!;
    const copyBox = (await copy.boundingBox())!;
    expect(Math.abs(copyBox.y - updateBox.y)).toBeLessThan(1);

    await screen.getByRole("button", { name: "Details" }).click();
    const command = screen.getByTestId("startup-error-install-command");
    await expect(command).toHaveText(IN_CONTAINER);
    expect(await command.evaluate((el) => el.scrollWidth <= el.clientWidth)).toBe(true);
    // More than one line: it wraps rather than clipping.
    const lineHeight = await command.evaluate((el) => parseFloat(getComputedStyle(el).lineHeight));
    expect((await command.boundingBox())!.height).toBeGreaterThan(lineHeight * 1.5);
    await expectCopyIsAButton(screen);
    const overflow = await page.evaluate(
      () => document.documentElement.scrollWidth - document.documentElement.clientWidth,
    );
    expect(overflow).toBeLessThanOrEqual(0);
  });

  test("Recreate container waits behind Details and opens its confirmation on screen", async ({ page }) => {
    const { screen } = await openRefusedSession(page);
    await expect(screen.getByRole("button", { name: "Recreate container" })).toHaveCount(0);
    await screen.getByRole("button", { name: "Details" }).click();
    const recreate = screen.getByRole("button", { name: "Recreate container" });
    await recreate.scrollIntoViewIfNeeded();
    await expect(recreate).toBeInViewport({ ratio: 1 });
    await recreate.click();
    const dialog = page.getByRole("dialog", { name: "Recreate container" });
    await expect(dialog).toContainText("story-adapter-out-of-date");
    await expect(page.getByTestId("recreate-container-confirm")).toBeInViewport({ ratio: 1 });
    const overflow = await page.evaluate(
      () => document.documentElement.scrollWidth - document.documentElement.clientWidth,
    );
    expect(overflow).toBeLessThanOrEqual(0);
    await dialog.getByRole("button", { name: "Cancel" }).click();
    await expect(dialog).toBeHidden();
  });
});

test("a newer adapter says to update AoE, and Use Terminal view confirms through the switch-view dialog", async ({
  page,
}) => {
  const mock = await mockAcpSession(page, {
    title: "story-adapter-newer",
    initialEvents: [
      {
        IncompatibleAgent: {
          // The Daemon's Debug form of the ACP protocol versions.
          detail: {
            kind: "unsupported_protocol_version",
            expected: "ProtocolVersion(1)",
            received: "ProtocolVersion(2)",
          },
        },
      },
      { AgentStartupError: { message: "the adapter speaks ACP protocol 2; this aoe speaks 1" } },
    ],
  });
  const disables: string[] = [];
  await page.route("**/api/sessions/*/acp/disable", (r) => {
    disables.push(r.request().url());
    return r.fulfill({ json: {} });
  });
  // The switch-view dialog asks what a switch does before it opens (#6211).
  await page.route("**/api/sessions/*/acp/terminal-check", (r) =>
    r.fulfill({ json: { context: "continues", reason: null, agent: "claude", container: null } }),
  );
  // Requests are routed in the order the page sends them, so once this one answers, any disable sent
  // before it has been recorded.
  await page.route("**/api/__barrier", (r) => r.fulfill({ json: {} }));
  const settled = () => page.evaluate(() => fetch("/api/__barrier").then(() => undefined));
  await page.route("**/api/system/update-status", (r) => r.fulfill({ json: { update_command: "brew upgrade aoe" } }));
  await page.route("**/api/sessions/*/acp/install-info", (r) =>
    r.fulfill({
      json: {
        agent: "claude",
        display_name: "Claude",
        install_command: "npm install -g @agentclientprotocol/claude-agent-acp@latest",
        npm_installable: true,
        install_allowed: false,
        install_blocked: "setting_off",
        sandboxed: false,
        container_install_command: null,
      },
    }),
  );
  await openStructuredSession(page, mock);
  const screen = page.getByTestId("acp-viewport").getByTestId("startup-error-screen");
  await expect(
    screen.getByRole("heading", { name: "Claude's adapter is newer than this version of AoE" }),
  ).toBeVisible();
  // The transcript and composer stay, with Send blocked by the card's reason, which names AoE as the card does.
  await expect(page.locator("[data-session-composer] textarea")).toBeDisabled();
  await expect(page.locator("[data-session-composer] textarea")).toHaveAttribute("placeholder", "Update AoE to send.");
  // The card owns recovery: no generic startup banner offers its own Install and retry, and the paired startup error
  // turns the empty transcript's starter prompts into the not-running line, so nothing else can send.
  await expect(page.getByTestId("startup-error-banner")).toHaveCount(0);
  await expect(page.getByTestId("acp-empty-not-running")).toBeVisible();
  await expect(page.getByRole("button", { name: "Explain this codebase" })).toHaveCount(0);
  await screen.getByRole("button", { name: "Details" }).click();
  await expect(screen.getByTestId("startup-error-aoe-update-command")).toHaveText("brew upgrade aoe");
  // Check again would restart it against the same AoE.
  await expect(screen.getByRole("button", { name: "Check again" })).toHaveCount(0);

  await screen.getByRole("button", { name: "Use Terminal view" }).click();
  const dialog = page.getByTestId("switch-view-dialog");
  await expect(dialog).toBeVisible();
  // The card only opens the confirmation; the switch waits for it.
  await settled();
  expect(disables).toEqual([]);
  await dialog.getByRole("button", { name: "Cancel" }).click();
  await expect(dialog).toBeHidden();
  await settled();
  expect(disables).toEqual([]);

  await screen.getByRole("button", { name: "Use Terminal view" }).click();
  await dialog.getByTestId("switch-view-confirm").click();
  await expect.poll(() => disables.length).toBe(1);
  await settled();
  expect(disables).toHaveLength(1);
});
