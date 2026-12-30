// Wizard project picker (#1219): Browse and Import tabs, extra repos, and scratch sessions (#1324).

import type { Page } from "@playwright/test";
import { test, expect } from "./helpers/mockedTest";
import {
  MOCK_AGENT,
  launch,
  openPanel,
  openWizard,
  selectAgent,
  sessionStub,
  showMoreOptions,
  startWizard,
  wizard,
} from "./helpers/wizard";

const option = (page: Page, text: string) => page.getByRole("option").filter({ hasText: text });

/** Mock a paginated home listing that honors `limit` and `filter` like the server. */
async function mockBrowse(page: Page, entries: { name: string; is_git_repo?: boolean }[]) {
  await page.route("**/api/filesystem/home", (r) => r.fulfill({ json: { path: "/home/user" } }));
  await page.route("**/api/filesystem/browse**", (r) => {
    const params = new URL(r.request().url()).searchParams;
    const limit = Number(params.get("limit") ?? "100");
    const filter = params.get("filter")?.toLowerCase() ?? "";
    const matching = entries
      .filter((e) => e.name.toLowerCase().includes(filter))
      .map((e) => ({ path: `/home/user/${e.name}`, is_dir: true, is_git_repo: false, ...e }));
    return r.fulfill({ json: { entries: matching.slice(0, limit), has_more: matching.length > limit } });
  });
}

/** Hold a GET until `release()`; `requested` resolves once the app has sent it. */
async function gateRoute(page: Page, url: string, json: unknown) {
  let release!: () => void;
  const gate = new Promise<void>((r) => (release = r));
  const requested = page.waitForRequest(url);
  await page.route(url, async (r) => {
    await gate;
    await r.fulfill({ json });
  });
  return { requested, release };
}

/** A built-in ACP agent the Import session tab offers. */
const builtin = (name: string, acp_command: string) => ({
  name,
  kind: "builtin",
  binary: name,
  host_only: false,
  installed: true,
  install_hint: "",
  acp_capable: true,
  acp_installed: true,
  acp_command,
});

/** A pick returns to the form, whose Project row names it. */
async function expectSelected(page: Page, path: string) {
  await expect(wizard(page).getByTestId("wizard-project-row")).toHaveAttribute("title", path);
}

test.describe("project tabs", () => {
  test("Browse tab pages beyond the first 100 entries and filters server-side", async ({ page }) => {
    const numbered = Array.from({ length: 124 }, (_, i) => ({ name: `project-${String(i + 1).padStart(3, "0")}` }));
    await mockBrowse(page, [
      ...numbered,
      { name: "project-125", is_git_repo: true },
      { name: "z-project", is_git_repo: true },
    ]);
    await startWizard(page, { sessions: [], project: false });

    await openWizard(page);
    await openPanel(page, "Project");
    await expect(option(page, "project-001")).toBeVisible();
    await expect(option(page, "project-125")).toHaveCount(0);
    await expect(page.getByText("Showing first 100 entries.")).toBeVisible();
    await page.getByRole("button", { name: "Load 100 more" }).click();
    await expect(option(page, "project-125")).toBeVisible();
    await expect(page.getByText("Load 100 more")).toHaveCount(0);
    await option(page, "project-125").click();
    await expectSelected(page, "/home/user/project-125");

    await page.getByRole("button", { name: "Close" }).click();
    await openWizard(page);
    await openPanel(page, "Project");
    await expect(option(page, "project-001")).toBeVisible();
    await expect(option(page, "z-project")).toHaveCount(0);
    await page.getByPlaceholder("Type to filter...").fill("z");
    await expect(option(page, "z-project")).toBeVisible();
    await expect(page.getByRole("button", { name: "Load 100 more" })).toHaveCount(0);
    await option(page, "z-project").click();
    await expectSelected(page, "/home/user/z-project");
  });
});

test.describe("project new session", () => {
  test("a new session from a Pi project does not inherit Yolo mode (#8530)", async ({ page }) => {
    const created = await startWizard(page, {
      sessions: [sessionStub({ tool: "pi", yolo_mode: true })],
      projects: [{ name: "example", path: "/tmp/example", scope: "global", pinned: false }],
      agents: [
        { ...MOCK_AGENT, name: "pi", binary: "pi", always_yolo: true, acp_capable: false },
        { ...MOCK_AGENT, name: "omp", binary: "omp", acp_capable: false },
      ],
      settings: { session: { yolo_mode_default: false } },
      project: false,
    });

    await page.getByRole("button", { name: "New session in example" }).click();
    await expect(wizard(page).getByTestId("wizard-agent-row")).toContainText("pi");
    await showMoreOptions(page);

    const yolo = wizard(page).getByRole("switch", { name: "Yolo mode" });
    await expect(yolo).toBeDisabled();
    await expect(yolo).toHaveAttribute("aria-checked", "true");

    await selectAgent(page, /^omp/);
    await expect(yolo).toBeEnabled();
    await launch(page);

    await expect.poll(() => created[0]?.tool).toBe("omp");
    expect(created[0]?.yolo_mode).toBe(false);
  });

  test("a project with no sessions opens on the profile default agent (#5008)", async ({ page }) => {
    const vibe = { ...MOCK_AGENT, name: "vibe", binary: "vibe" };
    await startWizard(page, {
      sessions: [],
      projects: [{ name: "example", path: "/work/example", scope: "global", pinned: false }],
      agents: [MOCK_AGENT, vibe],
      settings: { session: { default_tool: "vibe" } },
      project: false,
    });
    await page.getByTestId("sidebar-projects-toggle").click();
    await page.getByRole("button", { name: "New session in example" }).click();
    await expect(wizard(page).getByTestId("wizard-agent-row")).toContainText("vibe");
  });

  test("a project with no sessions opens with the Yolo and Sandbox defaults on (#5639)", async ({ page }) => {
    await startWizard(page, {
      docker: true,
      sessions: [],
      projects: [{ name: "example", path: "/work/example", scope: "global", pinned: false }],
      settings: { session: { yolo_mode_default: true }, sandbox: { enabled_by_default: true } },
      project: false,
    });
    await page.getByTestId("sidebar-projects-toggle").click();
    await page.getByRole("button", { name: "New session in example" }).click();
    await showMoreOptions(page);
    for (const label of ["Run in a safe container", "Yolo mode"]) {
      await expect(wizard(page).getByRole("switch", { name: label })).toHaveAttribute("aria-checked", "true");
    }
  });
});

test.describe("extra repos", () => {
  async function openPicker(page: Page) {
    await startWizard(page, {
      projects: [
        { name: "primary", path: "/tmp/example", scope: "global" },
        { name: "shared-lib", path: "/tmp/shared-lib", scope: "global" },
        { name: "docs", path: "/tmp/docs", scope: "profile" },
      ],
    });
    await openPanel(page, "Extra repos");
    // Scoped: the sidebar and the step's Saved projects list render the same projects.
    const picker = page.getByTestId("extra-repos-picker");
    const chip = (name: string) => picker.getByRole("button").filter({ hasText: new RegExp(`^${name}`) });
    return { picker, chip, input: page.getByPlaceholder("/path/to/another/repo") };
  }

  test("focus waits for projects to load and never overrides the user's choice", async ({ page }) => {
    await startWizard(page, {
      projects: [
        { name: "primary", path: "/tmp/example", scope: "global" },
        { name: "shared-lib", path: "/tmp/shared-lib", scope: "global" },
      ],
    });
    const { requested, release } = await gateRoute(page, "**/api/recent-projects", { projects: [] });
    await openPanel(page, "Extra repos");
    await requested;
    const input = page.getByPlaceholder("/path/to/another/repo");
    await expect(input).not.toBeFocused();
    await input.click();
    await input.pressSequentially("/tmp/other");
    release();
    const picker = page.getByTestId("extra-repos-picker");
    await expect(picker.getByLabel("Search projects")).toBeVisible();
    // React flushes the load commit's effects before rendering this keystroke, which lands in the path input only if focus stayed.
    await page.keyboard.press("x");
    await expect(input).toHaveValue("/tmp/otherx");
    await expect(input).toBeFocused();
  });

  test("saved projects render without the primary and toggle as chips", async ({ page }) => {
    const { picker, chip } = await openPicker(page);
    await expect(picker.getByText("Projects", { exact: true })).toBeVisible();
    await expect(chip("primary")).toHaveCount(0);
    await expect(chip("docs")).toBeVisible();
    await chip("shared-lib").first().click();
    await expect(page.getByText("1 selected")).toBeVisible();
    await page.getByRole("button", { name: "Remove shared-lib" }).click();
    await expect(page.getByText("none")).toBeVisible();
  });
});

test.describe("scratch sessions", () => {
  test("Cmd+Shift+N opens the wizard with scratch on; Cmd+Enter launches", async ({ page }) => {
    const created = await startWizard(page, { project: false });
    // The New session button doubles as a signal that the global shortcut handler is registered.
    await expect(page.getByRole("button", { name: /New session/ }).first()).toBeVisible();
    await page.keyboard.press("ControlOrMeta+Shift+KeyN");
    const w = wizard(page);
    await expect(w.getByRole("button", { name: /Launch session/ })).toBeVisible();
    await expect(w.getByTestId("wizard-project-row")).toContainText("Scratch");
    // Launch and its shortcut stay disabled until the profile defaults settle.
    await expect(w.getByRole("button", { name: /Launch session/ })).toBeEnabled();
    await page.keyboard.press("ControlOrMeta+Enter");
    // The server provisions the directory, so no path is sent.
    await expect.poll(() => created[0]?.scratch).toBe(true);
    expect(created[0]?.path).toBe("");
    expect(created[0]?.tool).toBe("mock-agent");
  });
});

test.describe("import session", () => {
  test("imports a pi session through the generic tab", async ({ page }) => {
    const importedProfiles: (string | null)[] = [];
    await page.route("**/api/importable-sessions**", (r) => {
      const agent = new URL(r.request().url()).searchParams.get("agent");
      importedProfiles.push(new URL(r.request().url()).searchParams.get("profile"));
      const sessions =
        agent === "pi"
          ? [
              {
                session_id: "pi-1",
                cwd: "/home/user/pi-project",
                title: "Refactor the parser",
                updated_at: "2026-01-01T00:00:00Z",
                cwd_exists: true,
              },
            ]
          : [];
      return r.fulfill({ json: { sessions, truncated: false } });
    });
    const created = await startWizard(page, {
      project: false,
      servedProfile: "work",
      profiles: [
        { name: "machine", is_default: true },
        { name: "work", is_default: false },
      ],
      agents: [builtin("claude", "claude-agent-acp"), builtin("pi", "pi-acp")],
    });
    await openWizard(page);
    await openPanel(page, "Project");
    const w = wizard(page);
    await w.getByRole("button", { name: "Import session", exact: true }).click();
    const agent = w.getByLabel("Agent to import from");
    await expect(agent).toBeFocused();
    await page.keyboard.press("s");
    await expect(page).not.toHaveURL(/settings/);
    await expect(agent).toBeFocused();
    await expect(agent).toHaveValue("claude");
    await agent.selectOption("pi");
    await w.getByRole("button").filter({ hasText: "Refactor the parser" }).click();
    await expectSelected(page, "/home/user/pi-project");
    await launch(page);
    await expect.poll(() => created[0]?.import_acp_session_id).toBe("pi-1");
    expect(created[0]).toMatchObject({ tool: "pi", path: "/home/user/pi-project", sandbox: false });
    expect(importedProfiles).toEqual(["work", "work"]);
    expect(created[0]?.profile).toBe("work");
  });
});
