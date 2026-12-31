import type { Page } from "@playwright/test";
import { test, expect } from "./helpers/mockedTest";
import { devices } from "@playwright/test";
import { mockAcpSession, openStructuredSession, stopped } from "./helpers/acpMock";

test.use({ ...devices["iPhone 13"] });

const LONG = "word-".repeat(120);

async function openToolCard(page: Page, about?: Record<string, unknown>) {
  const mock = await mockAcpSession(page, {
    title: "story-tool-wrap",
    about,
    initialEvents: [
      {
        ToolCallStarted: {
          tool_call: {
            id: "wrap-1",
            name: "mcp__demo__echo",
            kind: "other",
            args_preview: JSON.stringify({ count: 1 }),
            started_at: new Date().toISOString(),
          },
        },
      },
      // Plain text output follows the wrap setting; a long text field in the input would start wrapped regardless.
      { ToolCallCompleted: { tool_call_id: "wrap-1", is_error: false, content: LONG } },
      stopped(),
    ],
  });
  await openStructuredSession(page, mock);

  await page.getByRole("button").filter({ hasText: "Echo" }).first().tap();
}

// The setting reaches the block through /api/about, not through injected props.
test("acp_wrap_tool_output from /api/about makes blocks start wrapped", async ({ page }) => {
  await openToolCard(page, { acp_wrap_tool_output: true });

  const toggle = page.getByRole("button", { name: "Wrap", exact: true });
  await expect(toggle).toHaveAttribute("aria-pressed", "true");
  const block = page.locator("pre").filter({ hasText: "word-word-" }).first();
  await expect(block).toHaveClass(/wrap-lines/);
  expect(await block.evaluate((el) => el.scrollWidth > el.clientWidth)).toBe(false);
});
