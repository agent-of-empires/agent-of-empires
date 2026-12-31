// The startup error card for a sandboxed Session whose container is gone (#5652).

import type { Page } from "@playwright/test";

import { test, expect } from "./helpers/mockedTest";
import { mockAcpSession, openStructuredSession, waitForComposerConnected } from "./helpers/acpMock";
import { showMoreOptions, wizard } from "./helpers/wizard";

const TITLE = "story-container-gone";
const MESSAGE = "This Session's sandbox container is gone. Recreate it or start a new Session and container.";

const RECREATE_LINE = "This Session's sandbox container is gone. Recreate it to use this Session again.";

async function openGoneSession(page: Page, { readOnly = false, line = RECREATE_LINE, previouslyReady = false } = {}) {
  const failure = { AgentStartupError: { message: MESSAGE, cause: { kind: "container_missing" } } };
  const mock = await mockAcpSession(page, {
    title: TITLE,
    about: readOnly ? { read_only: true } : {},
    workerState: previouslyReady ? "running" : "absent",
    nativeAvailable: previouslyReady,
    acpSessionId: "acp-1",
    sessionFields: {
      is_sandboxed: true,
      group_path: "infra",
      acp_agent: "fake-agent",
    },
    initialEvents: previouslyReady ? [] : [failure],
  });
  const recreates: string[] = [];
  await page.route("**/api/sessions/*/recreate-container", (r) => {
    recreates.push(r.request().method());
    return r.fulfill({ json: {} });
  });
  await page.route("**/api/sessions/*/acp/install-info", (r) =>
    r.fulfill({
      json: {
        agent: "fake-agent",
        display_name: "Fake Agent",
        sandboxed: true,
      },
    }),
  );
  // The profile defaults to Terminal view, so a Structured view prefill has to survive it.
  await page.route(/\/api\/settings(\?.*)?$/, (r) => r.fulfill({ json: { acp: { structured_view: "terminal" } } }));
  await openStructuredSession(page, mock);
  if (previouslyReady) {
    await waitForComposerConnected(page);
    mock.setSessionFields({ acp_worker_state: "absent" });
    mock.setNativeState({ ready: false });
    mock.pushEvents([failure]);
  }
  // At the end of the transcript, not above it.
  const card = page.getByTestId("acp-viewport").locator('[data-testid="state-card"][data-state="container-gone"]');
  await expect(
    card.getByRole("heading", {
      name: "Fake Agent couldn't start in Structured view",
    }),
  ).toBeVisible();
  await expect(card.getByTestId("container-gone-line")).toHaveText(line);
  return { card, recreates };
}

const composer = (page: Page) => page.locator("[data-session-composer] textarea");

const noHorizontalScroll = (page: Page) =>
  page.evaluate(() => document.documentElement.scrollWidth - document.documentElement.clientWidth);

test.describe("at 375px", () => {
  test.use({ viewport: { width: 375, height: 812 } });

  test("Recreate container confirms, then hands over to the startup line", async ({ page }) => {
    const { card, recreates } = await openGoneSession(page, { previouslyReady: true });
    await expect(card.getByRole("button")).toHaveText([
      "Recreate container",
      "New Session in story-container-gone",
      "Details",
    ]);
    await expect(page.getByTestId("startup-error-banner")).toHaveCount(0);
    await expect(page.getByText("Fake Agent isn't running.")).toBeVisible();
    // A send would start the Session, rebuilding the container without the dialog's warning.
    await expect(composer(page)).toBeDisabled();
    await expect(composer(page)).toHaveAttribute("placeholder", "Recreate the container to send messages.");

    const recreate = card.getByRole("button", { name: "Recreate container" });
    const cardBox = (await card.boundingBox())!;
    const recreateBox = (await recreate.boundingBox())!;
    const newBox = (await card.getByRole("button", { name: /^New Session in/ }).boundingBox())!;
    expect(recreateBox.width).toBeGreaterThan(cardBox.width - 40);
    expect(newBox.y).toBeGreaterThan(recreateBox.y);
    expect(await noHorizontalScroll(page)).toBeLessThanOrEqual(0);

    await recreate.click();
    const dialog = page.getByRole("dialog", { name: "Recreate container" });
    await expect(dialog).toContainText(TITLE);
    expect(recreates).toEqual([]);
    await page.getByTestId("recreate-container-confirm").click();
    await expect(dialog).toBeHidden();
    expect(recreates).toEqual(["POST"]);
    await expect(page.getByTestId("startup-wait-line")).toBeVisible();
    await expect(card).toBeHidden();
    await expect(composer(page)).toBeEnabled();
  });

  test("New Session opens the wizard for this Project and Agent in Structured view, with Group empty", async ({
    page,
  }) => {
    const { card } = await openGoneSession(page);
    await card.getByRole("button", { name: "New Session in story-container-gone" }).click();
    const w = wizard(page);
    await showMoreOptions(page);
    await expect(w.getByTestId("wizard-project-row")).toHaveAttribute("title", `/tmp/${TITLE}`);
    await expect(w.getByTestId("wizard-agent-row")).toContainText("fake-agent");
    await expect(w.getByTestId("wizard-view-row")).toHaveCount(0);
    await expect(w.getByLabel("First message")).toBeVisible();
    await expect(w.getByRole("combobox", { name: "Group" })).toHaveValue("");
    await expect(w.locator("#wizard-title")).toHaveValue("");
  });
});

test.describe("at 1280px", () => {
  test.use({ viewport: { width: 1280, height: 800 } });

  test("a read-only dashboard asks the owner and offers no actions", async ({ page }) => {
    const { card } = await openGoneSession(page, {
      readOnly: true,
      line: "This Session's sandbox container is gone. Ask the owner to recreate the container.",
    });
    await expect(card.getByRole("button")).toHaveText(["Details"]);
    await expect(composer(page)).toHaveAttribute("placeholder", "Ask the owner to recreate the container.");
    await card.getByRole("button", { name: "Details" }).click();
    await expect(card.locator("pre")).toHaveText(MESSAGE);
  });
});
