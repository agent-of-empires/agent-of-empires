import { test, expect, type Page } from "./helpers/mockedTest";
import { mockStructuredSessionApis } from "./helpers/structuredSessionMocks";
import { sessionResponse } from "./helpers/sessions";

const SESSION_ID = "sess-acp-recall";
const TITLE = "acp-recall";

async function setup(page: Page, includeSibling = false) {
  await mockStructuredSessionApis(page, { id: SESSION_ID, title: TITLE, projectPath: "/tmp/acp-recall" });
  if (includeSibling) {
    await page.route(/\/api\/sessions(\?.*)?$/, (r) => {
      if (r.request().method() === "POST") return r.fulfill({ status: 400 });
      return r.fulfill({
        headers: { "aoe-runtime-epoch": "mock-runtime", "aoe-runtime-revision": "1" },
        json: {
          sessions: [
            sessionResponse({
              id: SESSION_ID,
              title: TITLE,
              project_path: "/tmp/acp-recall",
              branch: "focus-branch",
              status: "Running",
              view: "structured",
              acp_worker_state: "running",
              acp_session_id: "acp-mock",
              claude_fullscreen: false,
            }),
            sessionResponse({
              id: "sess-acp-sibling",
              title: `${TITLE} sibling`,
              project_path: "/tmp/acp-recall",
              branch: "focus-branch",
              status: "Stopped",
              view: "structured",
              acp_worker_state: "stopped",
              claude_fullscreen: false,
            }),
          ],
          workspace_ordering: [],
        },
      });
    });
  }
}

test.describe("Structured-view composer focus", () => {
  test("Ctrl+Q focuses the active workspace row even when its link targets another session", async ({ page }) => {
    await setup(page, true);
    await page.goto("/session/sess-acp-sibling");
    await expect(page.getByTestId("structured-view-root")).toBeVisible({ timeout: 10000 });

    const activeRow = page.getByRole("navigation", { name: "Sessions sidebar" }).locator("[data-active-session-row]");
    await expect(activeRow).toHaveAttribute("href", "/session/sess-acp-recall");
    await expect(activeRow).not.toHaveAttribute("aria-current");

    const composer = page.locator("[data-session-composer] textarea");
    await composer.focus();
    await page.keyboard.press("Control+q");
    await expect(activeRow).toBeFocused();
  });
});
