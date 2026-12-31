// Sidebar groupings (#1220, #1234, #1720, #5896): Repository, with the user's Groups nested under each repository
// header, and Groups, picked in the shared view menu, with per-grouping collapse persisted in localStorage.
// Bucketing is unit-tested in src/lib/__tests__/sidebarGroups.test.ts.

import { test, expect } from "./helpers/mockedTest";
import type { Locator, Page } from "@playwright/test";
import { installSidebarMocks, type MockSessionInput } from "./helpers/sidebarMocks";
import { sessionResponse } from "./helpers/sessions";
import { launch, mockWizardApis, sessionStub, wizard } from "./helpers/wizard";

const HEADER = "[data-testid='sidebar-group-header']";
const ROW = "[data-testid='sidebar-session-row']";
const VIEW_TOGGLE = "[data-testid='sidebar-view-toggle']";

function groupedSessions(): MockSessionInput[] {
  return [
    { id: "s-f1", title: "feat-one", project_path: "/tmp/project", branch: "feat/one", group: "feature" },
    { id: "s-f2", title: "feat-two", project_path: "/tmp/project", branch: "feat/two", group: "feature" },
    { id: "s-r1", title: "refac-one", project_path: "/tmp/project", branch: "refac/one", group: "refactor" },
  ];
}

async function gotoDesktop(page: Page) {
  await page.setViewportSize({ width: 1280, height: 720 });
  await page.goto("/");
}

async function recordArchives(page: Page, ids: string[], sessions?: MockSessionInput[]) {
  await page.route("**/api/sessions/*/archive", async (route) => {
    const id = decodeURIComponent(new URL(route.request().url()).pathname.split("/").at(-2)!);
    const input = sessions?.find((session) => session.id === id);
    ids.push(id);
    await route.fulfill({
      json: input
        ? sessionResponse({
            id,
            title: input.title,
            project_path: input.project_path,
            branch: input.branch,
            group_path: input.group ?? "",
            ...input.fields,
          })
        : sessionResponse({ id }),
    });
  });
}

async function pickGrouping(page: Page, toggle: Locator, target: "project" | "group") {
  await toggle.click();
  await page.getByTestId(`sidebar-view-group-${target}`).click();
  await expect(toggle).toHaveAttribute("data-group-by", target);
}

test.describe("sidebar Groups (#1234)", () => {
  test("Groups renders user groups by group_path; the pick and their collapse persist across reload", async ({
    page,
  }) => {
    const mocks = await installSidebarMocks(page, { sessions: groupedSessions() });
    await gotoDesktop(page);

    const headers = page.locator(HEADER);
    // One repository header with the two Groups nested inside it.
    await expect(headers).toHaveCount(3);
    await expect(page.locator(ROW)).toHaveCount(3);

    const viewToggle = page.locator(VIEW_TOGGLE);
    await expect(viewToggle).toHaveAttribute("data-group-by", "project");
    await pickGrouping(page, viewToggle, "group");
    await expect(viewToggle).toHaveAttribute("data-sort", "custom");
    expect(mocks.viewPatches).toEqual([{ group_by: "group" }]);

    await expect(headers).toHaveCount(2);
    await expect(page.locator(`${HEADER}[data-group-id='feature']`)).toBeVisible();
    await expect(page.locator(`${HEADER}[data-group-id='refactor']`)).toBeVisible();
    await expect(page.locator(ROW)).toHaveCount(3);

    const featureHeader = page.locator(`${HEADER}[data-group-id='feature']`);
    const featureExpand = featureHeader.locator("button[aria-expanded]");
    await expect(featureExpand).toHaveAttribute("aria-expanded", "true");

    await featureExpand.click();
    await expect(featureExpand).toHaveAttribute("aria-expanded", "false");
    await expect(page.getByText("feat-one")).toBeHidden();

    // The grouping comes back from the Daemon, the collapse from this browser.
    await page.reload();
    await expect(viewToggle).toHaveAttribute("data-group-by", "group");
    await expect(featureHeader.locator("button[aria-expanded]")).toHaveAttribute("aria-expanded", "false");

    // Collapse maps are per grouping.
    await pickGrouping(page, viewToggle, "project");
    for (const expand of await page.locator(`${HEADER} button[aria-expanded]`).all()) {
      await expect(expand).toHaveAttribute("aria-expanded", "true");
    }
  });
});

test.describe("sidebar group header + (#5498)", () => {
  test("opens the wizard on the remembered project with that group, and creates the session in it", async ({
    page,
  }) => {
    const created = await mockWizardApis(page, {
      projects: [],
      sessions: [sessionStub({ id: "s-f1", title: "feat-one", group_path: "feature" })],
    });
    await page.addInitScript(() => localStorage.setItem("aoe-new-session-last-project", "/tmp/remembered"));
    await gotoDesktop(page);
    await pickGrouping(page, page.locator(VIEW_TOGGLE), "group");

    await page
      .locator(`${HEADER}[data-group-id='feature']`)
      .getByRole("button", { name: "New session in feature" })
      .click();

    const w = wizard(page);
    await expect(w.getByTestId("wizard-project-row")).toHaveAttribute("title", "/tmp/remembered");
    await launch(page);
    await expect.poll(() => created.length).toBe(1);
    expect(created[0]).toMatchObject({ path: "/tmp/remembered", group: "feature" });
  });
});

test.describe("sidebar Repository grouping (#1720)", () => {
  test("a Group named after its repository renders its rows under the repo header (#5896)", async ({ page }) => {
    await installSidebarMocks(page, {
      sessions: [
        { id: "s-l1", title: "loose-one", project_path: "/tmp/project", branch: "loose/one" },
        { id: "s-p1", title: "same-one", project_path: "/tmp/project", branch: "same/one", group: "project" },
        { id: "s-x1", title: "fix-one", project_path: "/tmp/project", branch: "fix/one", group: "fix" },
      ],
    });
    await gotoDesktop(page);

    const repo = page.locator("[data-testid='sidebar-nested-repo']");
    await expect(repo.locator(HEADER)).toHaveCount(2);
    await expect(repo.locator("[data-testid='sidebar-nested-subgroup'] [data-group-id='fix']")).toBeVisible();
    await expect(repo.locator("[data-group-id='project']")).toHaveCount(0);
    await expect(repo.locator(ROW)).toHaveText([/loose-one/, /same-one/, /fix-one/]);

    await repo.locator(HEADER).first().locator("button[aria-expanded]").click();
    await expect(page.getByText("same-one")).toBeHidden();
  });

  test("a Shift+click range skips the rows hidden under a collapsed repo", async ({ page }) => {
    const sessions: MockSessionInput[] = ["a", "b", "c"].map((name) => ({
      id: `s-${name}`,
      title: `${name}-session`,
      project_path: `/tmp/repo-${name}`,
      branch: `feat/${name}`,
      group: "feature",
    }));
    const archived: string[] = [];
    await installSidebarMocks(page, { sessions });
    await recordArchives(page, archived, sessions);
    await gotoDesktop(page);

    // Hide repo B's row, then range from A to C across it.
    const repoB = page.locator("[data-testid='sidebar-nested-repo'][data-repo-id='/tmp/repo-b']");
    await repoB.locator(HEADER).first().locator("button[aria-expanded]").click();
    await expect(page.getByText("b-session")).toBeHidden();

    const row = (title: string) => page.locator(ROW).filter({ hasText: title });
    await row("a-session").click({ modifiers: ["Meta"] });
    await row("c-session").click({ modifiers: ["Shift"] });
    await row("c-session").click({ button: "right" });
    await page.getByTestId("sidebar-context-menu-bulk-archive").click();

    await expect.poll(() => archived.length).toBe(2);
    expect([...archived].sort()).toEqual(["s-a", "s-c"]);
  });
});

test.describe("sidebar view menu and Groups slices (#5896)", () => {
  test("bulk archive targets each selected row's own session when one workspace straddles two Groups", async ({
    page,
  }) => {
    // One workspace with a session in each of two Groups: Groups renders it twice, and the
    // alpha Group sorts first, so the workspace id alone resolves to its session.
    const sessions: MockSessionInput[] = [
      {
        id: "s-wait",
        group: "alpha",
        title: "wait-session",
        project_path: "/tmp/shared",
        branch: "feat/shared",
        fields: { status: "Waiting" },
      },
      {
        id: "s-run",
        group: "beta",
        title: "run-session",
        project_path: "/tmp/shared",
        branch: "feat/shared",
        fields: { status: "Running" },
      },
      {
        id: "s-other",
        title: "other-session",
        project_path: "/tmp/other",
        branch: "feat/other",
        fields: { status: "Running" },
      },
    ];
    const archived: string[] = [];
    await installSidebarMocks(page, { sessions });
    await recordArchives(page, archived, sessions);
    await gotoDesktop(page);
    await pickGrouping(page, page.locator(VIEW_TOGGLE), "group");

    await expect(page.getByText("wait-session")).toBeVisible();
    // Cmd rather than Ctrl: Chromium on macOS reads Ctrl+click as a secondary click.
    const [runRow, otherRow] = ["run-session", "other-session"].map((title) =>
      page.locator(ROW).filter({ hasText: title }),
    );
    await runRow!.click({ modifiers: ["Meta"] });
    await otherRow!.click({ modifiers: ["Meta"] });
    await otherRow!.click({ button: "right" });
    await page.getByTestId("sidebar-context-menu-bulk-archive").click();

    await expect.poll(() => archived.length).toBe(2);
    expect([...archived].sort()).toEqual(["s-other", "s-run"]);
  });
});
