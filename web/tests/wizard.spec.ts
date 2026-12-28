// New-session wizard: TUI-style rows, detail panels, agents, progress, and the create payload.

import type { Page } from "@playwright/test";
import { test, expect } from "./helpers/mockedTest";
import { mockStructuredSessionApis } from "./helpers/structuredSessionMocks";
import { clickSidebarSession, openMobileSidebar } from "./helpers/sidebar";
import {
  MOCK_AGENT,
  closePanel,
  launch,
  mockWizardApis,
  openPanel,
  openWizard,
  selectAgent,
  selectProject,
  setTitle,
  showMoreOptions,
  sessionStub,
  startWizard,
  wizard,
} from "./helpers/wizard";

const WORKTREE_ON = { settings: { worktree: { enabled: true } } };
const BRANCH_PLACEHOLDER = "Uses session title if empty";
const GROUP_LABEL = "Group";

const switchNamed = (page: import("@playwright/test").Page, name: string) => wizard(page).getByRole("switch", { name });

test.describe("essentials", () => {
  test("Cmd/Ctrl+Enter fires the create-session POST with the default worktree", async ({ page }) => {
    const created = await startWizard(page, WORKTREE_ON);
    // The recent project and default agent need no paging.
    await expect(page.getByRole("button", { name: "Next" })).toHaveCount(0);
    await setTitle(page, "kbd-launch");
    await page.keyboard.press("ControlOrMeta+Enter");
    await expect.poll(() => created[0]?.tool).toBe("mock-agent");
    expect(created[0]?.path).toBe("/tmp/example");
    expect(created[0]?.worktree_enabled).toBe(true);
    // The branch derives server-side from the title unless edited.
    expect(created[0]?.worktree_branch).toBeUndefined();
    expect(created[0]?.create_new_branch).toBe(true);
  });

  test("a project's New session button leaves Group empty although its latest session has one", async ({ page }) => {
    await startWizard(page, {
      project: false,
      sessions: [sessionStub({ group_path: "backend" })],
      groups: [{ path: "backend", session_count: 1, archived: false }],
    });
    await page
      .getByRole("button", { name: /New session in .*example/i })
      .first()
      .click();
    await expect(page.getByRole("heading", { name: "New session" })).toBeVisible();
    await expect(wizard(page).getByTestId("wizard-project-row")).toHaveAttribute("title", "/tmp/example");
    await showMoreOptions(page);
    await expect(wizard(page).getByLabel(GROUP_LABEL, { exact: true })).toHaveValue("");
  });
});

test("after the Daemon restarts with another Profile, an open form names the new one", async ({ page }) => {
  await startWizard(page, {
    servedProfile: "old",
    profiles: [
      { name: "old", is_default: true },
      { name: "new", is_default: false },
    ],
  });
  const profileRow = wizard(page).getByText("Profile", { exact: true }).locator("xpath=ancestor::button[1]");
  await expect(profileRow).toContainText("Server default (old)");
  // A new runtime epoch on the next sessions poll is how the dashboard learns of the restart.
  await page.route("**/api/about", (r) => r.fulfill({ json: { profile: "new" } }));
  await page.route(/\/api\/sessions(\?.*)?$/, (r) =>
    r.request().method() === "GET"
      ? r.fulfill({
          headers: { "aoe-runtime-epoch": "mock-runtime-2", "aoe-runtime-revision": "1" },
          json: { sessions: [sessionStub()], workspace_ordering: [] },
        })
      : r.fallback(),
  );
  await expect(profileRow).toContainText("Server default (new)", { timeout: 10_000 });
});

test.describe("modal focus", () => {
  test("Tab and Shift+Tab stay inside the wizard, and closing returns focus to the opener", async ({ page }) => {
    await startWizard(page, { project: false });
    const opener = page
      .locator('[data-testid="sidebar-group-header"]')
      .first()
      .getByRole("button", { name: /New session in /i });
    await opener.click();
    const w = wizard(page);
    await expect(w.getByLabel("First message")).toBeFocused();
    const insideWizard = () => page.evaluate(() => !!document.activeElement?.closest('[data-testid="session-wizard"]'));

    // Focus left behind the overlay enters the wizard on Tab.
    await opener.focus();
    await page.keyboard.press("Tab");
    expect(await insideWizard()).toBe(true);

    const close = w.getByRole("button", { name: "Close" });
    await close.focus();
    await page.keyboard.press("Shift+Tab");
    await expect(close).not.toBeFocused();
    expect(await insideWizard()).toBe(true);
    await page.keyboard.press("Tab");
    await expect(close).toBeFocused();

    for (let i = 0; i < 40; i++) {
      await page.keyboard.press("Tab");
      expect(await insideWizard()).toBe(true);
    }
    for (let i = 0; i < 40; i++) {
      await page.keyboard.press("Shift+Tab");
      expect(await insideWizard()).toBe(true);
    }

    await close.focus();
    await page.keyboard.press("Enter");
    await expect(w).toHaveCount(0);
    await expect(opener).toBeFocused();
  });
});

test.describe("companion extension offer", () => {
  const OFFER = {
    plugin_id: "dev.example.greeter",
    plugin_version: "1.0.0",
    tool: "fake-agent",
    display_name: "Fake Agent",
    targets: [
      "/home/somebody/.config/fake-agent/agent/extensions/session-id.js",
      "/home/somebody/.config/fake-agent/agent/extensions/status.js",
    ],
    is_update: false,
  };

  /** Holds the clock once the form is ready, so the moment the offer ignores answers ends only when a test ends it. */
  async function startWithOffer(page: Page) {
    const answers: string[] = [];
    await page.clock.install();
    const created = await startWizard(page);
    await page.route("**/api/plugins/agent-extensions/offer**", (r) => r.fulfill({ json: { offer: OFFER } }));
    await page.route("**/api/plugins/agent-extensions/decision", (r) => {
      answers.push(r.request().postDataJSON().action);
      return r.fulfill({ json: { ok: true } });
    });
    const launchButton = wizard(page).getByRole("button", { name: /Launch session/ });
    await expect(launchButton).toBeEnabled();
    await page.clock.pauseAt(new Date(Date.now() + 60_000));
    return { answers, created, launchButton, dialog: page.getByTestId("agent-extension-dialog") };
  }

  test("a second Enter decides nothing, and focus stays in the offer until Skip is answered", async ({ page }) => {
    const { answers, created, launchButton, dialog } = await startWithOffer(page);
    const targets = Array.from(
      { length: 12 },
      (_, i) => `/home/somebody/.config/fake-agent/agent/extensions/part-${i}.js`,
    );
    await page.route("**/api/plugins/agent-extensions/offer**", (r) =>
      r.fulfill({ json: { offer: { ...OFFER, targets } } }),
    );
    let refuse!: () => void;
    const held = new Promise<void>((resolve) => (refuse = resolve));
    await page.route("**/api/plugins/agent-extensions/decision", async (r) => {
      answers.push(r.request().postDataJSON().action);
      await held;
      const code = "elevation_required";
      await r.fulfill({ status: 403, headers: { "AoE-Error-Code": code }, json: { error: code } });
    });
    // Pending, so the form is still there to take focus from the passphrase prompt.
    await page.route("**/api/sessions", (r) =>
      r.request().method() === "POST" ? void created.push(r.request().postDataJSON()) : r.fallback(),
    );
    await launchButton.press("Enter");
    await expect(dialog.getByRole("button", { name: "Skip" })).toBeFocused();
    await page.keyboard.press("Enter");
    await page.clock.runFor(700);
    await expect(dialog).toBeVisible();
    expect(answers).toEqual([]);

    const lastFile = dialog.getByText(targets.at(-1)!);
    await expect(lastFile).not.toBeInViewport();
    await page.keyboard.press("Shift+Tab");
    await page.keyboard.press("End");
    await expect(lastFile).toBeInViewport();

    await page.keyboard.press("Tab");
    await page.keyboard.press("Enter");
    await expect.poll(() => answers).toEqual(["skip"]);
    await expect(dialog).toBeFocused();
    refuse();
    await expect.poll(() => created.length).toBe(1);
    await expect(page.getByLabel("Passphrase", { exact: true })).toBeFocused();
  });
});

test.describe("create progress", () => {
  for (const width of [1000, 390]) {
    test(`a create missing from the list keeps the retained view mounted at ${width}px`, async ({ page }) => {
      await page.addInitScript(() => {
        localStorage.setItem("aoe-web-settings", JSON.stringify({ persistentStructuredViews: true }));
      });
      await mockStructuredSessionApis(page, { id: "seed-session", title: "seed" });
      let release!: () => void;
      const held = new Promise<void>((resolve) => (release = resolve));
      const sessions = [sessionStub({ view: "structured", acp_worker_state: "running", acp_session_id: "acp-mock" })];
      await page.route("**/api/sessions/create-progress/**", (r) =>
        r.fulfill({ json: { stage: "running_hooks", hook: "npm install", session_id: "slow-session" } }),
      );
      await mockWizardApis(page, {
        sessions,
        settings: { web: { auto_open_plugin_panes: true } },
        onCreate: async (_body, route) => {
          await held;
          const session = sessionStub({ id: "slow-session", view: "structured", title: "slow-one" });
          sessions.push(session);
          await route.fulfill({ json: session });
          return true;
        },
      });
      // The Daemon has a pane entry for the new Session before the list returns its row.
      await page.route("**/api/plugins/ui-state", (r) =>
        r.fulfill({
          json: {
            entries: [
              {
                plugin_id: "acme.progress",
                slot: "pane",
                id: "details",
                session_id: "slow-session",
                payload: { title: "Details", default_location: "right", body: "Creation details" },
              },
            ],
            notifications: [],
          },
        }),
      );
      await page.setViewportSize({ width, height: 900 });
      await page.goto("/");
      if (width < 768) await openMobileSidebar(page);
      await clickSidebarSession(page, "seed");
      const composer = page.getByPlaceholder(/Send a message/);
      await expect(composer).toBeVisible({ timeout: 15_000 });
      await composer.evaluate((el) => el.setAttribute("data-test-owner", "seed"));
      if (width < 768) await openMobileSidebar(page);
      await openWizard(page);
      await selectProject(page, "/tmp/example");
      await launch(page);
      await expect(page.getByTestId("creating-session")).toBeVisible();
      await expect(page.getByTestId("right-dock-sheet")).toHaveCount(0);
      expect(await page.getByTestId("creating-session").evaluate((el) => !!el.closest("[inert]"))).toBe(false);
      // The global terminal shortcut must not replace the only available pane while its session row is missing.
      await page.keyboard.press("ControlOrMeta+`");
      await expect(page.getByTestId("creating-session")).toBeVisible();
      expect(await page.getByTestId("creating-session").evaluate((el) => !!el.closest("[inert]"))).toBe(false);
      await expect(page.getByTestId("mobile-paired-bar")).toHaveCount(0);
      const layout = () => page.evaluate(() => localStorage.getItem("aoe-pane-layout-v4"));
      const before = await layout();
      await page.evaluate(() => (document.activeElement as HTMLElement | null)?.blur());
      await page.keyboard.press("Shift+D");
      expect(await layout()).toBe(before);
      await page.keyboard.press("ControlOrMeta+Alt+b");
      expect(await layout()).toBe(before);
      await expect(page.getByTestId("creating-session")).toBeVisible();
      if (width < 768) {
        await page.getByRole("banner").getByRole("button", { name: "More options" }).click();
        await expect(page.getByRole("menuitem", { name: "This computer" })).toHaveCount(0);
        await page.keyboard.press("Escape");
        await expect(page.getByTestId("creating-session")).toBeVisible();
      }
      await expect(page.locator('[data-test-owner="seed"]')).toBeAttached();
      await expect(page.locator('[data-test-owner="seed"]')).toBeHidden();
      release();
      await expect(page.getByTestId("creating-session")).toHaveCount(0);
      if (width >= 768) {
        await expect(page.getByTestId("right-dock-sheet")).toBeVisible();
        await expect(page.locator('[data-testid^="pane-tab-terminal:"]')).toHaveCount(0);
        await page.evaluate(() => (document.activeElement as HTMLElement | null)?.blur());
        await page.keyboard.press("Shift+D");
        await expect(page.getByTestId("pane-tab-diff")).toBeVisible();
      } else {
        await page.getByRole("banner").getByRole("button", { name: "More options" }).click();
        await expect(page.getByRole("menuitem", { name: "This computer" })).toBeVisible();
        await page.keyboard.press("Escape");
        await openMobileSidebar(page);
      }
      await clickSidebarSession(page, "seed");
      await expect(page.locator('[data-test-owner="seed"]')).toBeVisible();
    });
  }

  test("a slow create opens its Session once the Daemon names it, with the running hook there", async ({ page }) => {
    let release!: () => void;
    const held = new Promise<void>((resolve) => (release = resolve));
    const polledKeys: string[] = [];
    await page.route("**/api/sessions/create-progress/**", (r) => {
      polledKeys.push(decodeURIComponent(new URL(r.request().url()).pathname.split("/").pop()!));
      return r.fulfill({
        json: {
          stage: "running_hooks",
          hook: "npm install",
          output: ["resolving deps", "added 12 packages"],
          session_id: "slow-session",
        },
      });
    });
    // The Daemon lists the row once the create answers, as it would have all along.
    const sessions = [sessionStub()];
    const created = await startWizard(page, {
      sessions,
      onCreate: async (_body, route) => {
        await held;
        const session = sessionStub({ id: "slow-session", title: "slow-one" });
        sessions.push(session);
        await route.fulfill({ json: session });
        return true;
      },
    });
    await launch(page);
    await expect(wizard(page)).toHaveCount(0);
    await expect(page).toHaveURL(/\/session\/slow-session$/);
    const creating = page.getByTestId("creating-session");
    await expect(creating.getByTestId("create-progress-hook")).toContainText("npm install");
    await expect(creating.getByTestId("create-progress-output")).toContainText("added 12 packages");
    expect(polledKeys[0]).toBe(created[0]?.idempotency_key);

    release();
    await expect(creating).toHaveCount(0);
    await expect(page.getByText('"slow-one" is ready')).toHaveCount(0);
    // Still on the Session once the next list read reconciles it, not back on the dashboard.
    await page.waitForResponse(/\/api\/sessions(\?.*)?$/);
    await expect(page).toHaveURL(/\/session\/slow-session$/);
    await expect(page.getByTestId("sidebar-session-row").filter({ hasText: "slow-one" })).toHaveAttribute(
      "aria-current",
      "page",
    );
    await expect(page.getByTestId("dashboard-new-session")).toHaveCount(0);
  });
});

test.describe("worktree and branch", () => {
  // #969: attaching to an existing branch sends create_new_branch false and hides the new-branch base picker.
  test("attach to existing branch hides Base branch; branch, group and extra args reach the create payload", async ({
    page,
  }) => {
    const created = await startWizard(page, WORKTREE_ON);
    await openPanel(page, "Worktree");
    const w = wizard(page);
    const attach = w.getByRole("switch", { name: /Attach to existing branch/ });
    await expect(attach).toHaveAttribute("aria-checked", "false");
    await w.getByPlaceholder(BRANCH_PLACEHOLDER).fill("feat/existing");
    await attach.click();
    await expect(attach).toHaveAttribute("aria-checked", "true");
    await expect(w.getByLabel("Base branch")).toHaveCount(0);
    await closePanel(page);
    // Fields from the form and the agent panel ride along in the same payload.
    await w.getByLabel(GROUP_LABEL, { exact: true }).fill("backend");
    await openPanel(page, "Agent");
    await w.getByPlaceholder("e.g. --port 8080").fill("--verbose");
    await closePanel(page);
    await launch(page);
    await expect.poll(() => created[0]?.create_new_branch).toBe(false);
    expect(created[0]).toMatchObject({
      worktree_enabled: true,
      worktree_branch: "feat/existing",
      group: "backend",
      extra_args: "--verbose",
    });
    expect(created[0]?.base_branch).toBeUndefined();
  });

  // #948
  test("Base branch fetches remote branches and fills from a pick", async ({ page }) => {
    const branchUrls: URL[] = [];
    await page.route("**/api/git/branches**", (r) => {
      branchUrls.push(new URL(r.request().url()));
      return r.fulfill({
        json: [
          { name: "main", is_current: true },
          { name: "feature/x", is_current: false },
          { name: "release-1.2", is_current: false, remote_only: true },
        ],
      });
    });
    await startWizard(page, WORKTREE_ON);
    await openPanel(page, "Worktree");
    const w = wizard(page);
    const baseInput = w.getByLabel("Base branch");
    await expect(baseInput).toBeVisible();
    await expect.poll(() => branchUrls.at(-1)?.searchParams.get("include_remote")).toBe("true");
    await baseInput.click();
    const option = w.getByRole("option", { name: /release-1\.2/ });
    await expect(option).toBeVisible();
    await option.click();
    await expect(baseInput).toHaveValue("release-1.2");
  });
});

test.describe("agents and presets", () => {
  test("wizard remembers the last-picked agent across reloads", async ({ page }) => {
    // A non-default tool, so a broken restore cannot pass via the default-agent fallback.
    const created = await startWizard(page, {
      agents: [MOCK_AGENT, { ...MOCK_AGENT, name: "codex", binary: "codex" }],
    });
    await selectAgent(page, /^codex/i);
    await launch(page);
    await expect.poll(() => created[0]?.tool).toBe("codex");
    // Saved after the create response, which lands after the request is captured.
    await expect.poll(() => page.evaluate(() => localStorage.getItem("aoe-acp-last-tool"))).toBe("codex");
    await page.reload();
    await openWizard(page);
    // The launched project is remembered too, so the form opens directly.
    await expect(wizard(page).getByTestId("wizard-project-row")).toHaveAttribute("title", "/tmp/example");
    await expect(wizard(page).getByTestId("wizard-agent-row")).toContainText("codex");
  });

  test("profile panel shows descriptions and selecting one applies its sandbox + yolo defaults", async ({ page }) => {
    const settingsProfiles: string[] = [];
    page.on("request", (req) => {
      if (new URL(req.url()).pathname === "/api/settings") {
        settingsProfiles.push(new URL(req.url()).searchParams.get("profile") ?? "");
      }
    });
    await startWizard(page, {
      docker: true,
      profiles: [
        { name: "default", is_default: true, description: "Stock setup with no overrides" },
        { name: "yolo-sandbox", is_default: false, description: "Auto-approve in a container" },
        { name: "no-desc", is_default: false },
      ],
      profileSettings: {
        "yolo-sandbox": {
          sandbox: { enabled_by_default: true, environment: ["FOO=bar"] },
          session: { yolo_mode_default: true, default_tool: "mock-agent" },
        },
      },
    });
    await openPanel(page, "Profile");
    const w = wizard(page);
    await expect(w.getByText("Workflow preset")).toBeVisible();
    // #949: descriptions render under names; profiles without one still appear.
    await expect(w.getByText("Stock setup with no overrides")).toBeVisible();
    await expect(w.getByText("Auto-approve in a container")).toBeVisible();
    await expect(w.getByRole("radio", { name: /no-desc/ })).toBeVisible();

    await w.getByRole("radio", { name: /yolo-sandbox/ }).click();
    // A pick returns to the form.
    await showMoreOptions(page);
    for (const label of ["Run in a safe container", "Yolo mode"]) {
      await expect(switchNamed(page, label)).toHaveAttribute("aria-checked", "true");
    }
    expect(settingsProfiles).toContain("yolo-sandbox");
  });

  test("shows and launches a configured custom agent without exposing sensitive fields", async ({ page }) => {
    const hidden = [
      "/opt/private/bin/remote-helper",
      "ssh prod.example.com remote-helper",
      "agent_detect_as",
      "shell string",
    ];
    const expectHidden = async (texts: string[]) => {
      for (const text of texts) await expect(page.locator("body")).not.toContainText(text);
    };
    const created = await startWizard(page, {
      agents: [
        { ...MOCK_AGENT, kind: "builtin", installed: false, install_hint: "install mock-agent" },
        { ...MOCK_AGENT, name: "remote-helper", kind: "custom", binary: hidden[0], acp_capable: false },
      ],
    });
    await showMoreOptions(page);
    const w = wizard(page);
    await openPanel(page, "Agent");
    await expect(w.getByText("No agents installed")).toHaveCount(0);
    await expect(w.getByRole("button", { name: /remote-helper/ })).toContainText("Custom");
    // Anchored: the recent-project row's label also mentions the seed session's tool.
    await expect(w.getByRole("button", { name: /^mock-agent/ })).toHaveCount(0);
    await closePanel(page);

    await selectAgent(page, /remote-helper/);
    await expectHidden(hidden);
    // Without agent_acp_cmd a custom agent is terminal-only; the override preview may show its binary by design.
    await expect(w.getByRole("radio", { name: "Structured view" })).toBeDisabled();
    await expect(w.getByTestId("wizard-structured-reason")).toContainText("has no Structured view command.");
    await openPanel(page, "Agent");
    await expectHidden(hidden.slice(1));
    await closePanel(page);
    await launch(page);
    await expect.poll(() => created[0]?.tool).toBe("remote-helper");
    expect(created[0]?.view === "structured").toBe(false);
    await expectHidden(hidden.slice(0, 3));
  });
});

test.describe("confirmations before create", () => {
  // #2045: glob volume_ignores expand once at create time, so a sandbox create confirms the snapshot first.
  test.describe("glob volume_ignores", () => {
    async function launchSandbox(page: import("@playwright/test").Page) {
      const acknowledged: number[] = [];
      await page.route("**/api/sandbox/volume-ignores-preview**", (r) =>
        r.fulfill({
          json: {
            acknowledged: false,
            globs: [
              {
                pattern: "**/bin",
                matched_paths: ["/workspace/example/src/App/bin", "/workspace/example/tests/Lib/bin"],
              },
              { pattern: "**/obj", matched_paths: ["/workspace/example/src/App/obj"] },
            ],
          },
        }),
      );
      await page.route("**/api/app-state/volume-ignores-globs-acknowledged", (r) => {
        if (r.request().method() === "POST") acknowledged.push(1);
        return r.fulfill({ json: { has_acknowledged_volume_ignores_globs: true } });
      });
      const created = await startWizard(page, { docker: true });
      await showMoreOptions(page);
      const sandbox = switchNamed(page, "Run in a safe container");
      await sandbox.click();
      await expect(sandbox).toHaveAttribute("aria-checked", "true");
      await launch(page);
      const dialog = page.getByTestId("volume-ignores-glob-dialog");
      await expect(dialog).toBeVisible();
      return { created, acknowledged, dialog };
    }

    test("modal shows the patterns and match count; Cancel aborts, Proceed with Don't show again creates", async ({
      page,
    }) => {
      const { created, acknowledged, dialog } = await launchSandbox(page);
      for (const text of ["**/bin", "**/obj", "3 directories"]) await expect(dialog).toContainText(text);
      expect(created).toHaveLength(0);
      await page.getByRole("button", { name: "Cancel" }).click();
      await expect(dialog).toHaveCount(0);
      expect(created).toHaveLength(0);
      expect(acknowledged).toHaveLength(0);

      await launch(page);
      await expect(dialog).toBeVisible();
      await page.getByTestId("volume-ignores-glob-dont-show-again").click();
      await page.getByTestId("volume-ignores-glob-proceed").click();
      await expect.poll(() => created.length).toBe(1);
      await expect.poll(() => acknowledged.length).toBe(1);
    });
  });
});

test.describe("Group field", () => {
  const GROUPS = [
    { path: "client", session_count: 0 },
    { path: "client/api", session_count: 2 },
    { path: "client/web", session_count: 1 },
    { path: "studio", session_count: 2 },
  ];

  test("arrows and Enter pick a group; Esc closes and keeps the text", async ({ page }) => {
    await startWizard(page, { groups: GROUPS });
    await showMoreOptions(page);
    const w = wizard(page);
    const field = w.getByRole("combobox", { name: "Group" });
    await field.click();
    await field.fill("client/");
    const list = w.getByRole("listbox", { name: "Groups" });
    await expect(list.getByRole("option")).toHaveCount(3);
    await expect(w.getByRole("option", { name: 'Create group "client/"' })).toHaveAttribute("aria-selected", "true");
    await page.keyboard.press("ArrowUp");
    await page.keyboard.press("ArrowUp");
    await expect(w.getByRole("option", { name: "client/api · 2 sessions" })).toHaveAttribute("aria-selected", "true");
    await page.keyboard.press("Enter");
    await expect(field).toHaveValue("client/api");
    await expect(list).toBeHidden();

    await field.fill("brand-new");
    await expect(list).toBeVisible();
    await page.keyboard.press("Escape");
    await expect(list).toBeHidden();
    await expect(field).toHaveValue("brand-new");
    await expect(w).toBeVisible();
  });
});

test.describe("View row", () => {
  test("arrow keys move between Structured view and Terminal view", async ({ page }) => {
    const created = await startWizard(page);
    await showMoreOptions(page);
    const w = wizard(page);
    const group = w.getByRole("radiogroup", { name: "View" });
    const structured = group.getByRole("radio", { name: "Structured view" });
    const terminal = group.getByRole("radio", { name: "Terminal view" });
    await expect(structured).toHaveAttribute("aria-checked", "true");
    // At md and up, label, summary and segments share one line.
    const row = w.getByTestId("wizard-view-row");
    const middle = async (el: import("@playwright/test").Locator) => {
      const box = (await el.boundingBox())!;
      return box.y + box.height / 2;
    };
    const line = await middle(group);
    expect(Math.abs((await middle(row.getByText("View", { exact: true }))) - line)).toBeLessThan(4);
    expect(Math.abs((await middle(row.getByText("plan, tool calls and diffs as cards"))) - line)).toBeLessThan(4);
    expect(
      await row.getByText("plan, tool calls and diffs as cards").evaluate((el) => el.scrollWidth <= el.clientWidth),
    ).toBe(true);
    await structured.focus();
    await page.keyboard.press("ArrowRight");
    await expect(terminal).toHaveAttribute("aria-checked", "true");
    await expect(terminal).toBeFocused();
    await expect(w.getByTestId("wizard-view-row")).toContainText("the Agent's own terminal UI");
    await launch(page);
    await expect.poll(() => created[0]?.view).toBe("terminal");
  });
});

test.describe("pull choice focus (#6112)", () => {
  const WAIT = "Wait for the update";
  const NOW = "Start now on the current image";

  async function openPullRow(page: Page, width: number, height: number) {
    let image: object = {};
    await page.route("**/api/sandbox/image-status**", (r) =>
      r.fulfill({ json: { dismissed: false, pull_blocked: null, pull_command: "", ...image } }),
    );
    const now = async (state: "available" | "current", downloading = false) => {
      image = {
        state,
        pull: downloading
          ? { state: "running", phase: "downloading", layers_done: 3, layers_known: 7 }
          : { state: "idle" },
      };
      // Past the wizard's 10 s between checks.
      await page.clock.runFor(10_000);
    };
    await page.clock.install();
    await startWizard(page, { docker: true, settings: { sandbox: { enabled_by_default: true } } });
    await page.setViewportSize({ width, height });
    await showMoreOptions(page);
    await now("available");
    const box = wizard(page).getByRole("checkbox", { name: "Pull latest image first" });
    return { now, box, choice: (name: string) => wizard(page).getByRole("radio", { name }) };
  }

  for (const width of [1280, 375]) {
    test(`at ${width}px focus follows the box and the choice as they swap, then goes to the Sandbox row`, async ({
      page,
    }) => {
      const { now, box, choice } = await openPullRow(page, width, 812);
      await box.focus();
      await now("available", true);
      await expect(choice(WAIT)).toBeFocused();
      // A screen reader's press checks a choice without moving the focus to it.
      await choice(NOW).evaluate((e: HTMLElement) => e.click());
      await expect(choice(NOW)).toBeChecked();
      await expect(choice(WAIT)).toBeFocused();
      await now("available");
      await expect(box).toBeFocused();
      await now("available", true);
      await expect(choice(NOW)).toBeFocused();
      await now("current");
      await expect(wizard(page).getByRole("button", { name: "Configure sandbox" })).toBeFocused();

      // With focus elsewhere, neither swap moves it.
      const title = wizard(page).locator("#wizard-title");
      await title.focus();
      await now("available", true);
      await expect(choice(NOW)).toBeVisible();
      await now("available");
      await expect(box).toBeVisible();
      await expect(title).toBeFocused();
      await now("available", true);
      await expect(choice(NOW)).toBeVisible();
      await expect(title).toBeFocused();
    });
  }

  test("a swap keeps the focus in view, but does not scroll back to a box scrolled away", async ({ page }) => {
    const { now, box, choice } = await openPullRow(page, 375, 500);
    await box.uncheck();
    // Leaves the box at the bottom edge, so the choice below it opens out of view.
    const top = wizard(page).getByTestId("wizard-project-row");
    await top.scrollIntoViewIfNeeded();
    await box.evaluate((e) => e.scrollIntoView({ block: "end" }));
    await now("available", true);
    await expect(choice(NOW)).toBeFocused();
    await expect(choice(NOW)).toBeInViewport();

    await top.scrollIntoViewIfNeeded();
    await expect(choice(NOW)).not.toBeInViewport();
    await now("available");
    await expect(box).toBeFocused();
    await expect(box).not.toBeInViewport();
  });

  test("a finished download does not scroll back to the box when the first choice was scrolled away", async ({
    page,
  }) => {
    // 1280x800 at 400% zoom: only a window this low can scroll the first choice away and keep the second.
    const { now, box, choice } = await openPullRow(page, 320, 200);
    await box.focus();
    await now("available", true);
    await expect(choice(WAIT)).toBeFocused();
    await choice(NOW).evaluate((e) => e.closest("label")!.scrollIntoView({ block: "start" }));
    await expect(choice(WAIT)).not.toBeInViewport();
    await expect(choice(NOW)).toBeInViewport();
    await now("available");
    await expect(box).toBeFocused();
    await expect(box).not.toBeInViewport();
  });
});

test.describe("create failure", () => {
  for (const width of [1280, 375]) {
    test(`a refused create shows its step, reference and a relaunch without Sandbox at ${width}px`, async ({
      page,
    }) => {
      let refusals = 0;
      await page.route("**/api/sandbox/volume-ignores-preview**", (r) =>
        r.fulfill({ json: { acknowledged: true, globs: [] } }),
      );
      const created = await startWizard(page, {
        docker: true,
        settings: { sandbox: { enabled_by_default: true } },
        onCreate: (_body, route) =>
          refusals++ === 0
            ? route
                .fulfill({
                  status: 400,
                  json: {
                    error: "sandbox_unavailable",
                    message: "Docker isn't running, so the Sandbox can't start. Start Docker, then try again.",
                    stage: "starting_container",
                    reference: "3f9c1a2b-77d0-4e0b-9b1f-0d3b5c2a11a1",
                  },
                })
                .then(() => true)
            : undefined,
      });
      await showMoreOptions(page);
      await page.setViewportSize({ width, height: width < 768 ? 812 : 900 });
      const w = wizard(page);
      await expect(switchNamed(page, "Run in a safe container")).toHaveAttribute("aria-checked", "true");
      await launch(page);

      const box = w.getByRole("alert").filter({ hasText: "The Sandbox couldn't start" });
      await expect(box).toBeFocused();
      await expect(box).toContainText("It failed while starting the container.");
      await expect(box).toContainText("Reference 3f9c1a2b… · in debug.log");
      await expect(w.getByTestId("wizard-sandbox-row")).toContainText("couldn't start");
      const relaunch = box.getByRole("button", { name: "Launch without Sandbox" });
      await expect(relaunch).toBeInViewport();
      await expect(w.getByRole("button", { name: /Launch session/ })).toBeInViewport();
      const overflow = await page.evaluate(
        () => document.documentElement.scrollWidth - document.documentElement.clientWidth,
      );
      expect(overflow).toBeLessThanOrEqual(0);
      const step = (await box.getByText("It failed while starting the container.").boundingBox())!;
      expect(step.height).toBeLessThanOrEqual(2 * 24);

      await relaunch.click();
      await expect.poll(() => created.length).toBe(2);
      expect(created[0]!.sandbox).toBeTruthy();
      expect(created[1]!.sandbox).toBeFalsy();
      expect(created[1]!.idempotency_key).not.toBe(created[0]!.idempotency_key);
      await expect(page.getByTestId("session-wizard")).toHaveCount(0);
    });
  }
});
