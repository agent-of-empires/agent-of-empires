import { test, expect } from "./helpers/mockedTest";
import { Page } from "@playwright/test";
import { openMobileSidebar } from "./helpers/sidebar";

// Mocked coverage for the active-project group header's "Project settings"
// action: an active project (one with live sessions) previously had no path
// to the base-branch/worktree/smart-rename override editor at all, which
// only lived in the sessionless Projects section (see ProjectsSection.tsx's
// "Project settings" row). This proves the group header offers the same
// editor, registering the repo on the fly when it was never explicitly saved.

interface MockSession {
  id: string;
  title: string;
  project_path: string;
  scratch?: boolean;
}

interface MockProject {
  name: string;
  path: string;
  scope: "global" | "profile";
  pinned: boolean;
  default_base_branch?: string;
}

async function mockApis(page: Page, sessions: MockSession[], projects: MockProject[]) {
  await page.route("**/api/login/status*", (r) => r.fulfill({ json: { required: false, authenticated: true } }));
  await page.route(/\/api\/sessions(\?.*)?$/, (r) => {
    if (r.request().method() !== "GET") return r.fulfill({ status: 400 });
    return r.fulfill({
      headers: { "aoe-runtime-epoch": "mock-runtime", "aoe-runtime-revision": "1" },
      json: {
        sessions: sessions.map((s) => ({
          id: s.id,
          title: s.title,
          project_path: s.project_path,
          scratch: s.scratch ?? false,
          tool: "claude",
          status: "Idle",
          yolo_mode: false,
          created_at: new Date().toISOString(),
          last_accessed_at: null,
          last_error: null,
          branch: null,
          main_repo_path: null,
          is_sandboxed: false,
          has_terminal: true,
          profile: "default",
          workspace_repos: [],
        })),
        workspace_ordering: [],
      },
    });
  });
  // GET lists the registry; POST registers (returns the created project).
  await page.route(/\/api\/projects(?:\?.*)?$/, (r) => {
    const method = r.request().method();
    if (method === "GET") return r.fulfill({ json: projects });
    if (method === "POST") {
      const body = r.request().postDataJSON() as { path: string };
      return r.fulfill({
        status: 201,
        json: { name: body.path.split("/").pop(), path: body.path, scope: "global", pinned: false },
      });
    }
    return r.fulfill({ status: 400 });
  });
  for (const path of ["settings", "themes", "agents", "groups", "devices", "docker/status", "about"]) {
    await page.route(`**/api/${path}`, (r) =>
      r.fulfill({ json: path === "about" ? { profile: "default" } : path === "docker/status" ? {} : [] }),
    );
  }
  await page.route("**/api/profiles", (r) =>
    r.fulfill({ json: [{ name: "default", description: null, is_default: true }] }),
  );
}

test.describe("Sidebar active-project settings (#4036)", () => {
  test("Project settings on an unregistered populated repo registers it, then opens the editor", async ({ page }) => {
    await mockApis(page, [{ id: "s-1", title: "Mongols", project_path: "/tmp/repo-a" }], []);
    await page.goto("/");
    await expect(page.locator("header")).toBeVisible();

    const header = page.locator("[data-testid='sidebar-group-header']").filter({ hasText: "repo-a" });
    await expect(header).toBeVisible();
    await header.click({ button: "right" });

    const post = page.waitForRequest((req) => req.url().endsWith("/api/projects") && req.method() === "POST");
    await page.locator("[data-testid='sidebar-group-context-menu-settings']").click();
    const req = await post;
    expect(req.postDataJSON()).toMatchObject({ path: "/tmp/repo-a", scope: "global" });

    await expect(page.getByTestId("project-form-modal")).toBeVisible();
    await expect(page.getByText("Edit project 'repo-a'")).toBeVisible();
  });

  test("Project settings on an already-registered repo opens the editor directly, no re-registration", async ({
    page,
  }) => {
    await mockApis(
      page,
      [{ id: "s-1", title: "Mongols", project_path: "/tmp/repo-a" }],
      [{ name: "repo-a", path: "/tmp/repo-a", scope: "global", pinned: false, default_base_branch: "develop" }],
    );
    await page.goto("/");
    await expect(page.locator("header")).toBeVisible();

    const header = page.locator("[data-testid='sidebar-group-header']").filter({ hasText: "repo-a" });
    await expect(header).toBeVisible();
    await header.click({ button: "right" });

    let posted = false;
    page.on("request", (req) => {
      if (req.url().endsWith("/api/projects") && req.method() === "POST") posted = true;
    });
    await page.locator("[data-testid='sidebar-group-context-menu-settings']").click();

    await expect(page.getByTestId("project-form-modal")).toBeVisible();
    await expect(page.getByText("Edit project 'repo-a'")).toBeVisible();
    // Path and Name are fixed when editing, so the folded More options takes focus.
    await expect(page.getByTestId("project-form-modal").getByRole("button", { name: /More options/ })).toBeFocused();
    expect(posted).toBe(false);
  });

  test("A registration that finishes after another project's editor opened leaves that editor open", async ({
    page,
  }) => {
    const registry: MockProject[] = [{ name: "repo-b", path: "/tmp/repo-b", scope: "global", pinned: false }];
    await mockApis(
      page,
      [
        { id: "s-1", title: "Mongols", project_path: "/tmp/repo-a" },
        { id: "s-2", title: "Huns", project_path: "/tmp/repo-b" },
      ],
      registry,
    );
    let releaseRegistration = () => {};
    const registrationHeld = new Promise<void>((resolve) => (releaseRegistration = resolve));
    await page.route(/\/api\/projects(?:\?.*)?$/, async (r) => {
      if (r.request().method() !== "POST") return r.fallback();
      await registrationHeld;
      registry.push({ name: "repo-a", path: "/tmp/repo-a", scope: "global", pinned: true });
      return r.fallback();
    });
    await page.goto("/");
    await expect(page.locator("header")).toBeVisible();
    const openSettings = async (repo: string) => {
      await page.locator("[data-testid='sidebar-group-header']").filter({ hasText: repo }).click({ button: "right" });
      await page.locator("[data-testid='sidebar-group-context-menu-settings']").click();
    };

    const post = page.waitForRequest((req) => req.url().endsWith("/api/projects") && req.method() === "POST");
    await openSettings("repo-a");
    await post;
    await openSettings("repo-b");
    await expect(page.getByText("Edit project 'repo-b'")).toBeVisible();

    releaseRegistration();
    await expect(
      page
        .locator("[data-testid='sidebar-group-header']")
        .filter({ hasText: "repo-a" })
        .getByTestId("sidebar-group-pinned-marker"),
    ).toBeVisible();

    await expect(page.getByText("Edit project 'repo-b'")).toBeVisible();
    await expect(page.getByText("Edit project 'repo-a'")).toHaveCount(0);
  });

  test("Edit settings on the synthetic Scratch group opens its own settings dialog, not the project form", async ({
    page,
  }) => {
    await mockApis(page, [{ id: "s-1", title: "Scratch chat", project_path: "/tmp/scratch/s-1", scratch: true }], []);
    // Overrides mockApis' generic `settings -> []` fallback: the modal reads `session` off an
    // object, matching the real `GET /api/settings` shape.
    await page.route("**/api/settings", (r) => {
      if (r.request().method() !== "GET") return r.fulfill({ status: 400 });
      return r.fulfill({ json: { session: {} } });
    });
    await page.goto("/");
    await expect(page.locator("header")).toBeVisible();

    const header = page.locator("[data-testid='sidebar-group-header']").filter({ hasText: "Scratch" });
    await expect(header).toBeVisible();
    await header.click({ button: "right" });
    await page.locator("[data-testid='sidebar-group-context-menu-settings']").click();

    await expect(page.getByTestId("scratch-overrides-modal")).toBeVisible();
    await expect(page.getByText("Scratch session settings")).toBeVisible();
    await expect(page.getByTestId("project-form-modal")).toHaveCount(0);
  });
  test("editing keeps focus on More options as it opens and closes, and focuses Base branch when it was left open", async ({
    page,
  }) => {
    await mockApis(
      page,
      [{ id: "s-1", title: "Mongols", project_path: "/tmp/repo-a" }],
      [{ name: "repo-a", path: "/tmp/repo-a", scope: "global", pinned: false, default_base_branch: "develop" }],
    );
    await page.goto("/");
    const header = page.locator("[data-testid='sidebar-group-header']").filter({ hasText: "repo-a" });
    const modal = page.getByTestId("project-form-modal");
    const openEditor = async () => {
      await header.click({ button: "right" });
      await page.locator("[data-testid='sidebar-group-context-menu-settings']").click();
      await expect(modal).toBeVisible();
    };
    await openEditor();
    const disclosure = modal.getByRole("button", { name: /More options/ });
    await expect(disclosure).toBeFocused();

    await page.keyboard.press("Space");
    await expect(disclosure, "opened by Space").toHaveAttribute("aria-expanded", "true");
    await expect(disclosure, "still focused once open").toBeFocused();
    await page.keyboard.press("Space");
    await expect(disclosure, "so a second Space closes it").toHaveAttribute("aria-expanded", "false");

    await page.keyboard.press("Space");
    await modal.getByRole("button", { name: "Cancel" }).click();
    await expect(modal).toHaveCount(0);
    await openEditor();
    await expect(modal.getByPlaceholder("Global default, then the repo's"), "left open last time").toBeFocused();
  });

  test("More options is a 44px tap target on a phone, folded and opened", async ({ page }) => {
    // The sidebar offers Add project only while its Projects section lists a Project with no Sessions.
    await mockApis(
      page,
      [{ id: "s-1", title: "Mongols", project_path: "/tmp/repo-a" }],
      [{ name: "saved-repo", path: "/work/saved-repo", scope: "global", pinned: false }],
    );
    await page.setViewportSize({ width: 375, height: 812 });
    await page.goto("/");
    await openMobileSidebar(page);
    await page.getByTestId("sidebar-projects-add").click();
    const disclosure = page.getByTestId("project-form-modal").getByRole("button", { name: /More options/ });
    await expect(disclosure).toBeVisible();
    expect((await disclosure.boundingBox())?.height, "folded").toBeGreaterThanOrEqual(44);
    await disclosure.click();
    await expect(disclosure).toHaveAttribute("aria-expanded", "true");
    expect((await disclosure.boundingBox())?.height, "opened").toBeGreaterThanOrEqual(44);
  });
});
