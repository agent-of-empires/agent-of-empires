import { test, expect } from "./helpers/mockedTest";
import { mockStaticApis } from "./helpers/apiMocks";
import { sessionResponse } from "./helpers/sessions";
import { Page } from "@playwright/test";

interface MockSession {
  id: string;
  title: string;
  project_path: string;
  branch: string | null;
  status?: string;
}

async function mockApis(page: Page, sessions: MockSession[]) {
  await mockStaticApis(page, { profiles: [{ name: "default", is_default: true }] });
  await page.route(/\/api\/sessions(\?.*)?$/, (r) => {
    if (r.request().method() !== "GET") return r.fulfill({ status: 400 });
    return r.fulfill({
      headers: { "aoe-runtime-epoch": "mock-runtime", "aoe-runtime-revision": "1" },
      json: {
        sessions: sessions.map((s) => sessionResponse({ ...s })),
        workspace_ordering: [],
      },
    });
  });
}

test.describe("Sidebar multi-session (#956)", () => {
  test("a deliberate desktop click navigates client-side and is not swallowed as a drag", async ({ page }) => {
    await mockApis(page, [
      {
        id: "sess-a",
        title: "Ethiopians",
        project_path: "/tmp/agent-of-empires",
        branch: null,
      },
      {
        id: "sess-b",
        title: "Celts",
        project_path: "/tmp/agent-of-empires",
        branch: null,
      },
    ]);

    let sessionDocumentRequests = 0;
    page.on("request", (request) => {
      if (request.resourceType() === "document" && /\/session\/sess-a$/.test(new URL(request.url()).pathname)) {
        sessionDocumentRequests += 1;
      }
    });

    await page.setViewportSize({ width: 1280, height: 720 });
    await page.goto("/session/sess-b");
    await expect(page.locator("header")).toBeVisible();
    await expect(page).toHaveURL(/\/session\/sess-b$/);

    const row = page.getByRole("link", { name: /Ethiopians/i });
    await expect(row).toHaveJSProperty("tagName", "A");
    await expect(row).toHaveAttribute("href", /\/session\/sess-a$/);
    const box = await row.boundingBox();
    expect(box).not.toBeNull();

    await page.mouse.move(box!.x + box!.width / 2, box!.y + box!.height / 2);
    await page.mouse.down();
    await page.waitForTimeout(220);
    await page.mouse.up();

    await expect(row).toHaveAttribute("data-active-session-row", "true");
    // The open row reads as a filled pill: its background differs from the sidebar's.
    const fill = await row.evaluate((el) => getComputedStyle(el).backgroundColor);
    expect(fill).not.toBe("rgba(0, 0, 0, 0)");
    await expect(page).toHaveURL(/\/session\/sess-a$/);
    expect(sessionDocumentRequests).toBe(0);
  });

  test("project group context menu archives every active session", async ({ page }) => {
    await mockApis(page, [
      {
        id: "sess-a",
        title: "Ethiopians",
        project_path: "/tmp/agent-of-empires",
        branch: null,
      },
      {
        id: "sess-b",
        title: "Celts",
        project_path: "/tmp/agent-of-empires",
        branch: null,
      },
    ]);

    const archived: string[] = [];
    await page.route("**/api/sessions/*/archive", async (r) => {
      const url = new URL(r.request().url());
      const id = url.pathname.split("/")[3];
      const body = r.request().postDataJSON() as { archived: boolean };
      if (body.archived) archived.push(id);
      await r.fulfill({ json: { id, archived_at: new Date().toISOString() } });
    });

    // The "archive all in project" action confirms first; accept it.
    let confirmText = "";
    page.on("dialog", (dialog) => {
      confirmText = dialog.message();
      void dialog.accept();
    });

    await page.setViewportSize({ width: 1280, height: 720 });
    await page.goto("/");
    await expect(page.locator("header")).toBeVisible();

    const projectHeader = page.locator('[data-testid="sidebar-group-header"][data-group-id="/tmp/agent-of-empires"]');
    await projectHeader.click({ button: "right" });
    const menu = page.locator("[data-testid='sidebar-group-context-menu']");
    await expect(menu).toBeVisible();

    const archiveAll = menu.locator("[data-testid='sidebar-group-context-menu-archive-all']");
    await expect(archiveAll).toHaveText("Archive all (2)");
    await archiveAll.click();

    await expect.poll(() => archived.slice().sort()).toEqual(["sess-a", "sess-b"]);
    expect(confirmText).toContain("Archive all 2 sessions");
  });
});
