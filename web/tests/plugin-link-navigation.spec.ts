// #4089: plugin UI links may target aoe's own origin (relative paths, since a plugin cannot know aoe's real host).
// Those navigate via the SPA router; external links open a new tab. Href classification is unit-tested in
// src/lib/__tests__/pluginHref.test.ts.

import { test, expect } from "./helpers/mockedTest";
import { mockStaticApis, mockSessionShellApis } from "./helpers/apiMocks";
import { sessionResponse } from "./helpers/sessions";
import type { Page } from "@playwright/test";

async function mockApis(page: Page, uiEntries: unknown[]) {
  await mockStaticApis(page);
  await mockSessionShellApis(page);
  await page.route(/\/api\/sessions(\?.*)?$/, (r) => {
    if (r.request().method() !== "GET") return r.fulfill({ status: 400 });
    return r.fulfill({
      headers: { "aoe-runtime-epoch": "mock-runtime", "aoe-runtime-revision": "1" },
      json: {
        sessions: [sessionResponse({ id: "sess-a", title: "Ethiopians", project_path: "/tmp/agent-of-empires" })],
        workspace_ordering: [],
      },
    });
  });
  await page.route("**/api/plugins/ui-state", (r) => r.fulfill({ json: { entries: uiEntries, notifications: [] } }));
}

// Two row-badges on sess-a's row: an internal link and an external one.
const UI_ENTRIES = [
  {
    plugin_id: "acme.kit",
    slot: "row-badge",
    id: "settings-link",
    session_id: "sess-a",
    payload: { text: "acme: settings link", href: "/settings" },
  },
  {
    plugin_id: "acme.kit",
    slot: "row-badge",
    id: "external-link",
    session_id: "sess-a",
    payload: { text: "acme: pr link", href: "https://github.com/o/r/pull/1" },
  },
];

test.describe("Plugin UI link navigation (#4089)", () => {
  test("plugin keybinds use republished links without ever opening the palette", async ({ page }) => {
    const entries = [{ ...UI_ENTRIES[1]!, payload: { text: "Old PR", href: "https://example.com/old" } }];
    await mockApis(page, entries);
    await page.route("**/api/plugins/commands", (route) =>
      route.fulfill({
        json: {
          commands: [
            {
              fqid: "plugin.acme.kit.open",
              plugin_id: "acme.kit",
              id: "open",
              title: "Open PR",
              description: "",
              keybinds: ["Ctrl+G"],
              action: { kind: "open-ui-link", slot: "row-badge", id: "external-link" },
            },
          ],
        },
      }),
    );
    await page.setViewportSize({ width: 1280, height: 800 });
    const commands = page.waitForResponse("**/api/plugins/commands");
    await page.goto("/session/sess-a");
    await commands;
    await expect(page.getByRole("link", { name: "Old PR", exact: true })).toBeVisible();
    entries[0] = { ...entries[0]!, payload: { text: "Fresh PR", href: "https://example.com/fresh" } };
    await expect(page.getByRole("link", { name: "Fresh PR", exact: true })).toBeVisible();
    await expect(page.getByPlaceholder("Search actions, sessions, settings…")).toHaveCount(0);
    await page.getByRole("button", { name: "More options", exact: true }).focus();
    const [opened] = await Promise.all([page.context().waitForEvent("page"), page.keyboard.press("Control+g")]);
    await expect(opened).toHaveURL("https://example.com/fresh");
    await expect(page.getByPlaceholder("Search actions, sessions, settings…")).toHaveCount(0);
  });

  test("an external link opens a new tab; an internal relative link routes without a page load", async ({ page }) => {
    await mockApis(page, UI_ENTRIES);
    let documentRequests = 0;
    page.on("request", (request) => {
      if (request.resourceType() === "document" && new URL(request.url()).pathname === "/settings") {
        documentRequests += 1;
      }
    });
    await page.setViewportSize({ width: 1280, height: 800 });
    await page.goto("/");
    // exact: true: a badge's name is otherwise a substring of its parent
    // sidebar row's own accessible name (which concatenates all its badges).
    const settingsLink = page.getByRole("link", { name: "acme: settings link", exact: true });

    const [external] = await Promise.all([
      page.context().waitForEvent("page"),
      page.getByRole("link", { name: "acme: pr link", exact: true }).click(),
    ]);
    await expect(external).toHaveURL("https://github.com/o/r/pull/1");
    await expect(page).toHaveURL("/");

    await settingsLink.click();
    await expect(page).toHaveURL(/\/settings$/);
    expect(documentRequests).toBe(0);
  });
});
