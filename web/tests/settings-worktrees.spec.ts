// Settings › New Sessions › Worktrees: the worktree rows with a live path preview, the two `session` rows the page
// shows, and the closed Advanced fold, on a desktop and on a phone. A canned schema and a stateful settings store
// stand in for the Daemon. SettingsView.worktrees.test.tsx pins the row order and the Defaults side.

import { devices, type Page } from "@playwright/test";
import { test, expect } from "./helpers/mockedTest";
import { mockSettingsApis } from "./helpers/apiMocks";

const ALLOW = { policy: "allow" };
const ELEV = { policy: "requires_elevation", reason: "worktree config affects host filesystem" };
const here = { web_tab: "worktrees" };

// Labels and summaries as the real `#[setting(...)]` attributes serve them.
const SCHEMA = [
  { section: "worktree", field: "enabled", label: "Use a worktree for new Sessions", widget: { kind: "toggle" } },
  {
    section: "worktree",
    field: "path_template",
    label: "Where worktrees go",
    widget: { kind: "text" },
    summary: "{repo-name} and {branch} are filled in. Relative paths start from the repository.",
  },
  {
    section: "worktree",
    field: "bare_repo_path_template",
    label: "Where worktrees go for a bare repository",
    widget: { kind: "text" },
    advanced: true,
  },
  {
    section: "worktree",
    field: "auto_cleanup",
    label: "Remove the worktree with the Session",
    widget: { kind: "toggle" },
  },
  {
    section: "worktree",
    field: "delete_branch_on_cleanup",
    label: "Delete the branch too",
    widget: { kind: "toggle" },
    advanced: true,
  },
  {
    section: "worktree",
    field: "workspace_path_template",
    label: "Where multi-repo workspaces go",
    widget: { kind: "text" },
    advanced: true,
  },
  {
    section: "worktree",
    field: "workspace_by_default",
    label: "Workspace by Default",
    widget: { kind: "toggle" },
    advanced: true,
  },
  {
    section: "worktree",
    field: "init_submodules",
    label: "Set up submodules",
    widget: { kind: "toggle" },
    advanced: true,
  },
  {
    section: "worktree",
    field: "default_base_branch",
    label: "Base branch for new worktrees",
    widget: { kind: "optional_text" },
    advanced: true,
  },
  {
    section: "session",
    field: "pre_trust_agent_folders",
    label: 'Skip the Agent\'s "trust this folder?" prompt',
    widget: { kind: "toggle" },
    ...here,
  },
  {
    section: "session",
    field: "tie_workdir_to_name",
    label: "Name the worktree folder after the Session title",
    widget: { kind: "toggle" },
    web_write: ALLOW,
    ...here,
  },
  {
    section: "session",
    field: "smart_rename",
    label: "Smart Session Rename",
    widget: { kind: "toggle" },
    web_write: ALLOW,
  },
].map((d) => ({
  category: d.section,
  description: "",
  profile_overridable: true,
  validation: { rule: "none" },
  advanced: false,
  web_write: ELEV,
  ...d,
}));

async function installMocks(page: Page) {
  const settings: Record<string, Record<string, unknown>> = {
    worktree: {
      enabled: true,
      path_template: "../{repo-name}-worktrees/{branch}",
      auto_cleanup: true,
      bare_repo_path_template: "./{branch}",
      delete_branch_on_cleanup: false,
      workspace_path_template: "../{repo-name}-workspaces/{branch}",
      workspace_by_default: false,
      init_submodules: true,
      default_base_branch: null,
    },
    session: { pre_trust_agent_folders: false, tie_workdir_to_name: true, smart_rename: true },
  };
  const patches: Array<Record<string, unknown>> = [];
  await mockSettingsApis(page, { schema: SCHEMA, settings: () => settings });
  await page.route(
    (url) => url.pathname === "/api/settings",
    (route) => {
      if (route.request().method() !== "PATCH") return route.fallback();
      const body = route.request().postDataJSON() as Record<string, Record<string, unknown>>;
      patches.push(body);
      for (const [section, fields] of Object.entries(body)) settings[section] = { ...settings[section], ...fields };
      return route.fulfill({ json: { ok: true } });
    },
  );
  return { settings, patches };
}

// Every advanced worktree row, in registry order.
const FOLDED = [
  "Where worktrees go for a bare repository",
  "Delete the branch too",
  "Where multi-repo workspaces go",
  "Workspace by Default",
  "Set up submodules",
  "Base branch for new worktrees",
];

async function checkWorktreesPage(page: Page) {
  const { settings, patches } = await installMocks(page);
  await page.goto("/settings/worktrees");

  const rows = [
    "Use a worktree for new Sessions",
    "Where worktrees go",
    "Remove the worktree with the Session",
    'Skip the Agent\'s "trust this folder?" prompt',
    "Name the worktree folder after the Session title",
  ];
  for (const label of rows) await expect(page.getByText(label, { exact: true })).toBeVisible();
  await expect(page.getByText("Smart Session Rename")).toHaveCount(0);

  const fold = page.getByRole("button", { name: /Advanced/ });
  await expect(fold).toHaveAttribute("aria-expanded", "false");
  await expect(fold).toContainText("Bare repositories, workspaces, submodules");
  for (const label of FOLDED) await expect(page.getByText(label, { exact: true })).toHaveCount(0);

  // The preview describes the field and follows typing before anything saves.
  const input = page.getByRole("textbox", { name: "Where worktrees go" });
  await expect(input).toHaveAccessibleDescription(/For my-app on fix-login → \.\.\/my-app-worktrees\/fix-login/);
  // The Daemon keeps every space in a folder name, so the preview shows both and still wraps on a phone.
  await input.fill("../My  Worktrees/{branch}");
  const path = page.locator('[data-settings-field="worktree.path_template"] [id$="-note"] code').last();
  await expect.poll(() => path.evaluate((el) => (el as HTMLElement).innerText)).toBe("../My  Worktrees/fix-login");
  await input.fill(`~/wt/{repo-name}/${"very-long-folder-name/".repeat(6)}{branch}`);
  await expect(path).toContainText("very-long-folder-name/very-long-folder-name/");
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth)).toBe(true);
  await input.fill("~/wt/{repo-name}/{branch}-{session-id}");
  await expect(input).toHaveAccessibleDescription(
    /For my-app on fix-login in Session 1a2b3c4d → ~\/wt\/my-app\/fix-login-1a2b3c4d/,
  );
  await input.press("Enter");
  const typed = { worktree: { path_template: "~/wt/{repo-name}/{branch}-{session-id}" } };
  await expect.poll(() => patches).toEqual([typed]);

  // Enter keeps the focus, so typing goes on in the same field.
  await page.keyboard.type("/more");
  await expect(input).toHaveValue(`${typed.worktree.path_template}/more`);
  await expect(path).toHaveText("~/wt/my-app/fix-login-1a2b3c4d/more");
  await page.keyboard.press("Enter");
  const typedMore = { worktree: { path_template: `${typed.worktree.path_template}/more` } };
  await expect.poll(() => patches).toEqual([typed, typedMore]);

  // A session row on this page saves to the session section.
  await page.getByRole("switch", { name: "Name the worktree folder after the Session title" }).click();
  await expect.poll(() => settings.session.tie_workdir_to_name).toBe(false);
  // Both saves have landed, so one made while typing, with the first text, would show here too.
  expect(patches).toEqual([typed, typedMore, { session: { tie_workdir_to_name: false } }]);

  await fold.click();
  for (const label of FOLDED) await expect(page.getByText(label, { exact: true })).toBeVisible();
}

test("Worktrees shows its rows, previews the path as typed and folds the rest", async ({ page }) => {
  await checkWorktreesPage(page);
});

test.describe("on a phone", () => {
  test.use({ viewport: devices["iPhone 13"].viewport, hasTouch: true, isMobile: true });

  test("Worktrees shows its rows, previews the path as typed and folds the rest", async ({ page }) => {
    await checkWorktreesPage(page);
  });
});
