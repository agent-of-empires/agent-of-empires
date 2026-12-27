import type { Page } from "@playwright/test";
import { test, expect } from "./helpers/mockedTest";
import { agentMessageChunk, mockAcpSession, openStructuredSession, stopped } from "./helpers/acpMock";
import { iPhone13 } from "./helpers/viewports";

// Requests through the service worker pass the mocks by in WebKit.
test.use({ ...iPhone13, serviceWorkers: "block" });

const LAST = 64;
const paragraph = (n: number) =>
  `Paragraph ${n}. ${"The garden plan lists beds, seeds and the week to plant them in. ".repeat(4)}`;
const conversation = Array.from({ length: 8 }, (_, turn) => [
  { UserPromptSent: { text: `Question ${turn + 1}`, prompt_id: `p${turn + 1}`, attachments: [] } },
  agentMessageChunk(Array.from({ length: 8 }, (_, i) => paragraph(turn * 8 + i + 1)).join("\n\n")),
  stopped(),
]).flat();

async function openConversation(page: Page) {
  const mock = await mockAcpSession(page, { title: "Garden planner", initialEvents: conversation });
  await openStructuredSession(page, mock);
  await expect(page.getByText(`Paragraph ${LAST}.`)).toBeInViewport();
}

test("a tap elsewhere closes Send options, and new text does not bring it back", async ({ page }) => {
  // Safari on iPhone leaves the focus where it was when a button is tapped; the engines here move it.
  await page.addInitScript(() =>
    document.addEventListener("mousedown", (e) => {
      if ((e.target as Element).closest("button")) e.preventDefault();
    }),
  );
  await page.route("**/acp/scheduled-prompts", (r) => r.fulfill({ json: [] }));
  await openConversation(page);
  const options = page.getByRole("button", { name: "Send options" });
  const menu = page.getByRole("group", { name: "Send later" });
  const message = page.locator("[data-session-composer] textarea");

  await message.fill("Water the beds");
  await options.tap();
  await expect(menu).toBeVisible();
  await page.getByTestId("acp-viewport").tap({ position: { x: 40, y: 100 } });
  await expect(menu).toBeHidden();

  await options.tap();
  await expect(menu).toBeVisible();
  await message.fill("");
  await expect(options).toBeDisabled();
  await message.fill("Plant the seeds");
  await expect(options).toBeEnabled();
  await expect(menu).toBeHidden();
});
