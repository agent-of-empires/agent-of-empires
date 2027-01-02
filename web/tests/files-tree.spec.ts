// Files pane project tree: drag and drop on desktop, long-press actions on a phone.

import type { Page } from "@playwright/test";
import { test, expect } from "./helpers/mockedTest";
import { mockTerminalApis } from "./helpers/terminal-mocks";
import { clickSidebarSession } from "./helpers/sidebar";
import { mockSessionsList } from "./helpers/sessions";
import { openPanelsByDefault } from "./helpers/apiMocks";
import { diffFileResponse, diffFilesResponse, mockDiffFiles } from "./helpers/diffMocks";
import { pickPhoneView } from "./helpers/phoneViews";
import { iPhone13 } from "./helpers/viewports";

test("dragging a file onto a folder moves it into that folder, and .git rows refuse the drop", async ({ page }) => {
  await mockTerminalApis(page);
  await openPanelsByDefault(page);
  await page.setViewportSize({ width: 1280, height: 720 });
  await page.addInitScript(() =>
    window.localStorage.setItem("aoe-web-settings", JSON.stringify({ fileEditing: true })),
  );
  const listings: Record<string, { name: string; kind: string }[]> = {
    "": [
      { name: ".git", kind: "dir" },
      { name: "docs", kind: "dir" },
      { name: "src", kind: "dir" },
      { name: "wt", kind: "dir" },
    ],
    src: [{ name: "a.rs", kind: "file" }],
    // A linked worktree's `.git` is a file; dropping on it must not mean its folder.
    wt: [{ name: ".git", kind: "file" }],
  };
  await page.route("**/api/sessions/*/files?*", (r) => {
    const path = new URL(r.request().url()).searchParams.get("path") ?? "";
    return r.fulfill({ json: { entries: listings[path] ?? [], truncated: false } });
  });
  const moved = new Promise<unknown>((resolve) => {
    void page.route("**/api/sessions/*/files/move", async (r) => {
      resolve(r.request().postDataJSON());
      await r.fulfill({ status: 204 });
    });
  });

  await page.goto("/session/pinch-test");
  await page.getByTestId("pane-menu-toggle").click();
  await page.getByTestId("pane-toggle-files").click();
  await page.getByRole("button", { name: "src", exact: true }).click();
  await page.getByRole("button", { name: "wt", exact: true }).click();
  const file = page.getByRole("button", { name: "a.rs", exact: true });
  // Not through to the folder behind the row: the first move must be the one onto docs.
  await file.dragTo(page.locator('[data-path=".git"]'));
  await file.dragTo(page.locator('[data-path="wt/.git"]'));
  await file.dragTo(page.getByRole("button", { name: "docs", exact: true }));

  expect(await moved).toEqual({ from: "src/a.rs", to: "docs/a.rs" });
});

/** At a desktop width whose right dock is a sheet over the main area, opens src/a.rs from the Files sheet. */
async function openFromFilesSheet(page: Page) {
  await mockTerminalApis(page);
  await openPanelsByDefault(page);
  // Between the phone and inline widths the right dock is a sheet over the main area.
  await page.setViewportSize({ width: 1000, height: 720 });
  await page.addInitScript(() =>
    window.localStorage.setItem("aoe-web-settings", JSON.stringify({ fileEditing: true })),
  );
  await page.route("**/api/sessions/*/files/move", (r) => r.fulfill({ status: 204 }));
  const listings: Record<string, { name: string; kind: string }[]> = {
    "": [{ name: "src", kind: "dir" }],
    src: [{ name: "a.rs", kind: "file" }],
  };
  await page.route("**/api/sessions/*/files?*", (r) => {
    const path = new URL(r.request().url()).searchParams.get("path") ?? "";
    return r.fulfill({ json: { entries: listings[path] ?? [], truncated: false } });
  });
  await page.route("**/api/sessions/*/file?*", (r) =>
    r.fulfill({ json: { content: "fn main() {}\n", version: "v1", is_binary: false, truncated: false } }),
  );

  await page.goto("/session/pinch-test");
  await page.getByTestId("pane-menu-toggle").click();
  await page.getByTestId("pane-toggle-files").click();
  await page.getByRole("button", { name: "src", exact: true }).click();
  await page.getByRole("button", { name: "a.rs", exact: true }).click();
  return listings;
}

test("Back from a file opened in the desktop Files sheet reopens the sheet on its row", async ({ page }) => {
  const listings = await openFromFilesSheet(page);
  await expect(page.getByRole("button", { name: "a.rs", exact: true })).toHaveCount(0);
  await page.getByRole("button", { name: /Back/ }).click();

  await expect(page.getByRole("button", { name: "a.rs", exact: true })).toBeFocused();

  // Renamed from the reopened sheet while open, the file still leads Back to its row, and to the Files tab when
  // another tab of its group was shown meanwhile.
  await page.getByRole("button", { name: "a.rs", exact: true }).click();
  await page.getByTestId("pane-menu-toggle").click();
  await page.getByTestId("pane-toggle-files").click();
  listings.src = [{ name: "b.rs", kind: "file" }];
  await page.getByRole("button", { name: "a.rs", exact: true }).press("F2");
  await page.getByRole("textbox", { name: "New name" }).fill("b.rs");
  await page.getByRole("textbox", { name: "New name" }).press("Enter");
  await expect(page.getByRole("button", { name: "b.rs", exact: true })).toBeVisible();
  await page.getByTestId("pane-tab-diff").click();
  await page.getByTestId("right-dock-sheet-backdrop").click({ position: { x: 10, y: 300 } });
  await page.getByRole("button", { name: /Back/ }).click();
  await expect(page.getByRole("button", { name: "b.rs", exact: true })).toBeFocused();
});

test.describe("phone", () => {
  test.use(iPhone13);

  // iOS fires no contextmenu on a touch hold, and Chromium's emulation fires none either.
  test("a long-press on a row opens its actions", async ({ page }) => {
    await mockTerminalApis(page);
    await page.addInitScript(() =>
      window.localStorage.setItem("aoe-web-settings", JSON.stringify({ fileEditing: true })),
    );
    const entries = [{ name: "notes.md", kind: "file" }];
    await page.route("**/api/sessions/*/files?*", (r) => r.fulfill({ json: { entries, truncated: false } }));

    await page.goto("/session/pinch-test");
    await pickPhoneView(page, "Files");
    const box = (await page.getByRole("button", { name: "notes.md", exact: true }).boundingBox())!;
    const cdp = await page.context().newCDPSession(page);
    const touch = { x: box.x + 30, y: box.y + box.height / 2, id: 1 };
    await cdp.send("Input.dispatchTouchEvent", { type: "touchStart", touchPoints: [touch] });
    await expect(page.getByRole("menuitem", { name: "Rename" })).toBeVisible();
    await cdp.send("Input.dispatchTouchEvent", { type: "touchEnd", touchPoints: [] });
    // The hold must not also open the file.
    await expect(page.getByRole("button", { name: /Back/ })).toHaveCount(0);
  });

  test("a new file does not take the Diff view back after a switch to it while the Daemon created it", async ({
    page,
  }) => {
    await mockTerminalApis(page);
    await page.addInitScript(() =>
      window.localStorage.setItem("aoe-web-settings", JSON.stringify({ fileEditing: true })),
    );
    await mockDiffFiles(page, diffFilesResponse([{ path: "app.rs" }]));
    await page.route(/\/api\/sessions\/[^/]+\/diff\/file\?/, (r) =>
      r.fulfill({ json: diffFileResponse({ path: "app.rs" }, "a\n", "b\n") }),
    );
    await page.route("**/api/sessions/*/files?*", (r) => r.fulfill({ json: { entries: [], truncated: false } }));
    await page.route("**/api/sessions/*/file?*", (r) =>
      r.fulfill({ json: { content: "", version: "v1", is_binary: false, truncated: false } }),
    );
    const created = Promise.withResolvers<void>();
    await page.route("**/api/sessions/*/files", async (r) => {
      if (r.request().method() !== "POST") return r.fallback();
      await created.promise;
      await r.fulfill({ status: 204 });
    });

    await page.goto("/session/pinch-test");
    const read = filesRead(page);
    await pickPhoneView(page, "Diff");
    await page.getByRole("button", { name: "app.rs" }).click();
    await pickPhoneView(page, "Files");
    await newFile(page, "new.rs");
    await pickPhoneView(page, "Diff");
    const answered = page.waitForResponse((r) => r.request().method() === "POST" && r.url().endsWith("/files"));
    created.resolve();
    await answered;
    // One that started later and opens shows the first was handled by then.
    await pickPhoneView(page, "Files");
    await newFile(page, "later.rs");
    await expect(page.getByRole("button", { name: /Back/ })).toBeVisible();
    await expect.poll(() => read).toEqual(["later.rs"]);
  });
});

test("closing a file from the Files sheet by its tab leaves the sheet closed", async ({ page }) => {
  await openFromFilesSheet(page);
  await page.getByTestId("main-view-tab-agent").click();
  await page.getByRole("button", { name: "Close a.rs" }).click();
  await expect(page.getByTestId("main-view-tabs")).toHaveCount(0);
  await expect(page.getByTestId("right-dock-sheet-backdrop")).toHaveCount(0);
});

for (const change of ["deleted", "renamed"] as const) {
  test(`a file opened through a link whose target is ${change} while it loads never shows what it read before`, async ({
    page,
  }) => {
    await mockTerminalApis(page);
    await openPanelsByDefault(page);
    await page.setViewportSize({ width: 1280, height: 720 });
    await page.addInitScript(() =>
      window.localStorage.setItem("aoe-web-settings", JSON.stringify({ fileEditing: true })),
    );
    const entries = [
      { name: "link.rs", kind: "symlink" },
      { name: "real.rs", kind: "file" },
    ];
    await page.route("**/api/sessions/*/files?*", (r) => {
      if (r.request().method() === "DELETE") return r.fulfill({ status: 204 });
      // A link to a file is no folder to list.
      if (new URL(r.request().url()).searchParams.get("path")) return r.fulfill({ status: 400 });
      return r.fulfill({ json: { entries, truncated: false } });
    });
    await page.route("**/api/sessions/*/files/move", (r) => r.fulfill({ status: 204 }));
    const held = Promise.withResolvers<void>();
    let reads = 0;
    await page.route("**/api/sessions/*/file?*", async (r) => {
      // The first read was served before the change; the link dangles after it.
      if (++reads > 1) return r.fulfill({ status: 404 });
      await held.promise;
      await r.fulfill({ json: { content: "old text", is_binary: false, truncated: false, tree_path: "real.rs" } });
    });

    await page.goto("/session/pinch-test");
    await page.getByTestId("pane-menu-toggle").click();
    await page.getByTestId("pane-toggle-files").click();
    await page.getByRole("button", { name: "link.rs", exact: true }).click();
    await expect.poll(() => reads).toBe(1);
    const real = page.getByRole("button", { name: "real.rs", exact: true });
    const done = page.waitForResponse((r) =>
      change === "deleted"
        ? r.request().method() === "DELETE" && /\/files\?/.test(r.url())
        : r.request().method() === "POST" && r.url().endsWith("/files/move"),
    );
    if (change === "deleted") {
      await real.press("Delete");
      await page.getByTestId("delete-entry-confirm").click();
    } else {
      await real.press("F2");
      await page.getByRole("textbox", { name: "New name" }).fill("moved.rs");
      await page.getByRole("textbox", { name: "New name" }).press("Enter");
    }
    await done;
    held.resolve();
    await expect(page.getByText("Failed to load file")).toBeVisible();
    expect(reads).toBe(2);
    await expect(page.getByText("old text")).toHaveCount(0);
  });
}

// The project files viewers read, in order.
function filesRead(page: Page) {
  const read: string[] = [];
  page.on("request", (r) => {
    const url = new URL(r.url());
    if (/\/sessions\/[^/]+\/file$/.test(url.pathname)) read.push(url.searchParams.get("path")!);
  });
  return read;
}

async function newFile(page: Page, name: string) {
  await page.getByRole("button", { name: "New file" }).click();
  await page.getByRole("textbox", { name: "File name" }).fill(name);
  await page.getByRole("textbox", { name: "File name" }).press("Enter");
}

test("a new file does not replace a file opened from another tab while the Daemon created it", async ({ page }) => {
  await mockTerminalApis(page);
  await openPanelsByDefault(page);
  await page.setViewportSize({ width: 1280, height: 720 });
  await page.addInitScript(() =>
    window.localStorage.setItem("aoe-web-settings", JSON.stringify({ fileEditing: true })),
  );
  await mockDiffFiles(page, diffFilesResponse([{ path: "app.rs" }]));
  await page.route(/\/api\/sessions\/[^/]+\/diff\/file\?/, (r) =>
    r.fulfill({ json: diffFileResponse({ path: "app.rs" }, "a\n", "b\n") }),
  );
  await page.route("**/api/sessions/*/file?*", (r) =>
    r.fulfill({ json: { content: "", version: "v1", is_binary: false, truncated: false } }),
  );
  const created = Promise.withResolvers<void>();
  await page.route("**/api/sessions/*/files", async (r) => {
    if (r.request().method() !== "POST") return r.fallback();
    await created.promise;
    await r.fulfill({ status: 204 });
  });

  await page.goto("/session/pinch-test");
  await page.getByTestId("pane-menu-toggle").click();
  await page.getByTestId("pane-toggle-files").click();
  const read = filesRead(page);
  await newFile(page, "new.rs");
  // Diff takes the Files tab's place in its group, so the tree unmounts while the Daemon works.
  await page.getByTestId("pane-tab-diff").click();
  await page.getByRole("button", { name: "app.rs" }).click();
  await expect(page.getByTestId("main-view-tabs")).toContainText("app.rs");

  const answered = page.waitForResponse((r) => r.request().method() === "POST" && r.url().endsWith("/files"));
  created.resolve();
  await answered;
  await expect(page.getByTestId("main-view-tabs")).toContainText("app.rs");
  // One that started later and opens shows the first was handled by then.
  await page.getByTestId("pane-tab-files").click();
  await newFile(page, "later.rs");
  await expect(page.getByTestId("main-view-tabs")).toContainText("later.rs");
  await expect.poll(() => read).toEqual(["later.rs"]);
});

// Shown by a tab click, or the Agent by its shortcut, the main area is not the late file's to take.
for (const [way, before, after] of [
  [
    "a tab click",
    (page: Page) => page.getByTestId("main-view-tab-agent").click(),
    (page: Page) => page.getByTestId("main-view-tab-file").click(),
  ],
  [
    "the Agent shortcut",
    async () => {},
    async (page: Page) => {
      await page.keyboard.press("ControlOrMeta+Backquote");
      await page.keyboard.press("ControlOrMeta+Backquote");
      await expect(page.getByTestId("main-view-tab-agent")).toHaveAttribute("aria-selected", "true");
    },
  ],
] as const) {
  test(`a new file does not take the main area back after ${way} while the Daemon created it`, async ({ page }) => {
    await mockTerminalApis(page);
    await openPanelsByDefault(page);
    await page.setViewportSize({ width: 1280, height: 720 });
    await page.addInitScript(() =>
      window.localStorage.setItem("aoe-web-settings", JSON.stringify({ fileEditing: true })),
    );
    await page.route("**/api/sessions/*/files?*", (r) =>
      r.fulfill({ json: { entries: [{ name: "a.rs", kind: "file" }], truncated: false } }),
    );
    await page.route("**/api/sessions/*/file?*", (r) =>
      r.fulfill({ json: { content: "", version: "v1", is_binary: false, truncated: false } }),
    );
    const created = Promise.withResolvers<void>();
    await page.route("**/api/sessions/*/files", async (r) => {
      if (r.request().method() !== "POST") return r.fallback();
      await created.promise;
      await r.fulfill({ status: 204 });
    });

    await page.goto("/session/pinch-test");
    await page.getByTestId("pane-menu-toggle").click();
    await page.getByTestId("pane-toggle-files").click();
    const read = filesRead(page);
    await page.getByRole("button", { name: "a.rs", exact: true }).click();
    await before(page);
    await newFile(page, "new.rs");
    await after(page);

    const answered = page.waitForResponse((r) => r.request().method() === "POST" && r.url().endsWith("/files"));
    created.resolve();
    await answered;
    await newFile(page, "later.rs");
    await expect(page.getByTestId("main-view-tabs")).toContainText("later.rs");
    await expect.poll(() => read).toEqual(["a.rs", "later.rs"]);
  });
}

test("a new file that lands after a Session switch does not open in the new Session", async ({ page }) => {
  await mockTerminalApis(page);
  await mockSessionsList(page, () => ["one", "two"].map((id) => ({ id, title: id, project_path: "/tmp/project" })));
  await page.setViewportSize({ width: 1280, height: 720 });
  await page.addInitScript(() =>
    window.localStorage.setItem("aoe-web-settings", JSON.stringify({ fileEditing: true })),
  );
  await page.route("**/api/sessions/*/file?*", (r) =>
    r.fulfill({ json: { content: "", version: "v1", is_binary: false, truncated: false } }),
  );
  const created = Promise.withResolvers<void>();
  await page.route("**/api/sessions/*/files", async (r) => {
    if (r.request().method() !== "POST") return r.fallback();
    await created.promise;
    await r.fulfill({ status: 204 });
  });

  await page.goto("/session/one");
  await page.getByTestId("pane-menu-toggle").click();
  await page.getByTestId("pane-toggle-files").click();
  const read = filesRead(page);
  await newFile(page, "new.rs");
  await clickSidebarSession(page, "two");
  await expect(page).toHaveURL(/\/session\/two/);

  const answered = page.waitForResponse((r) => r.request().method() === "POST" && r.url().endsWith("/files"));
  created.resolve();
  await answered;
  await expect(page.getByTestId("main-view-tabs")).toHaveCount(0);
  await page.getByTestId("pane-menu-toggle").click();
  await page.getByTestId("pane-toggle-files").click();
  await newFile(page, "later.rs");
  await expect(page.getByTestId("main-view-tabs")).toContainText("later.rs");
  await expect.poll(() => read).toEqual(["later.rs"]);
});
