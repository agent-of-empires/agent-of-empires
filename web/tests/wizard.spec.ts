// New-session wizard: TUI-style rows, detail panels, agents, progress, and the create payload.

import type { Page } from "@playwright/test";
import { test, expect } from "./helpers/mockedTest";
import {
  CLAUDE_AGENT,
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
  test("the form shows one row per field; worktree details open in a panel", async ({ page }) => {
    await startWizard(page, WORKTREE_ON);
    await showMoreOptions(page);
    const w = wizard(page);
    await expect(w.getByTestId("wizard-project-row")).toHaveAttribute("title", "/tmp/example");
    await expect(w.locator("#wizard-title")).toHaveValue("");
    await expect(w.getByTestId("wizard-agent-row")).toContainText("claude");
    await expect(wizard(page).getByRole("radio", { name: "Structured view" })).toHaveAttribute("aria-checked", "true");
    await expect(switchNamed(page, "Yolo mode")).toHaveAttribute("aria-checked", "false");
    await expect(switchNamed(page, "Create a worktree")).toHaveAttribute("aria-checked", "true");
    await expect(w.getByTestId("wizard-worktree-row")).toContainText("auto, new branch");
    await expect(w.getByRole("button", { name: /Launch session/ })).toBeVisible();
    await expect(w.getByPlaceholder(BRANCH_PLACEHOLDER)).toHaveCount(0);

    await openPanel(page, "Worktree");
    await expect(w.getByPlaceholder(BRANCH_PLACEHOLDER)).toBeVisible();
    await expect(w.getByRole("switch", { name: /Attach to existing branch/ })).toBeVisible();
    await expect(w.getByLabel("Base branch")).toBeVisible();
    await expect(w.getByRole("button", { name: /Launch session/ })).toHaveCount(0);
    await w.getByPlaceholder(BRANCH_PLACEHOLDER).fill("feat/rows");
    await closePanel(page);
    await expect(w.getByTestId("wizard-worktree-row")).toContainText("feat/rows, new branch");

    const group = w.getByLabel(GROUP_LABEL, { exact: true });
    await group.fill("backend");
    await expect(group).toHaveValue("backend");
  });

  test("structured_view = terminal selects Terminal view and creates a terminal (#3517)", async ({ page }) => {
    const created = await startWizard(page, { settings: { acp: { structured_view: "terminal" } } });
    await showMoreOptions(page);
    await expect(wizard(page).getByRole("radio", { name: "Structured view" })).toHaveAttribute("aria-checked", "false");
    await launch(page);
    await expect.poll(() => created[0]?.view).toBe("terminal");
  });

  test("Launch button shows the submitting state while the create POST is in flight", async ({ page }) => {
    let release!: () => void;
    const held = new Promise<void>((resolve) => (release = resolve));
    await startWizard(page, {
      onCreate: async (_body, route) => {
        await held;
        await route.fulfill({ json: { session: { id: "new-session" } } });
        return true;
      },
    });
    const launchBtn = page.getByRole("button", { name: /Launch session/ });
    await expect(launchBtn).toBeEnabled();
    await launchBtn.click();
    await expect(page.getByText("Creating session...")).toBeVisible();
    release();
  });

  test("Cmd/Ctrl+Enter fires the create-session POST with the default worktree", async ({ page }) => {
    const created = await startWizard(page, WORKTREE_ON);
    // The recent project and default agent need no paging.
    await expect(page.getByRole("button", { name: "Next" })).toHaveCount(0);
    await setTitle(page, "kbd-launch");
    await page.keyboard.press("ControlOrMeta+Enter");
    await expect.poll(() => created[0]?.tool).toBe("claude");
    expect(created[0]?.path).toBe("/tmp/example");
    expect(created[0]?.worktree_enabled).toBe(true);
    // The branch derives server-side from the title unless edited.
    expect(created[0]?.worktree_branch).toBeUndefined();
    expect(created[0]?.create_new_branch).toBe(true);
  });

  test("group-level New session button prefills the wizard with the repo path", async ({ page }) => {
    await startWizard(page, { project: false });
    const groupHeader = page.locator('[data-testid="sidebar-group-header"]').first();
    await expect(groupHeader).toBeVisible();
    await groupHeader.getByRole("button", { name: /New session in /i }).click();
    await expect(page.getByRole("heading", { name: "New session" })).toBeVisible();
    // Scoped: the sidebar row behind the modal shows the same path.
    await expect(wizard(page).getByTestId("wizard-project-row")).toHaveAttribute("title", "/tmp/example");
    await expect(wizard(page).getByRole("button", { name: /Launch session/ })).toBeEnabled();
    // A Structured session with its project chosen starts on the First message.
    await expect(wizard(page).getByLabel("First message")).toBeFocused();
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

  test("wizard overlay outranks the z-50 tooltip layer on mobile", async ({ page }) => {
    // Tooltips portal a fixed z-50 span to body; an equal-z overlay loses to the later DOM node.
    await mockWizardApis(page, { sessions: [] });
    await page.setViewportSize({ width: 390, height: 844 });
    await page.goto("/");
    await openWizard(page);
    // Paint order, not the z-index value: a z-[60] inside the shell's fixed layers still
    // ranks below a body-level z-50 tooltip.
    const tooltipOnTop = await wizard(page).evaluate((sheet) => {
      const tip = document.createElement("span");
      tip.className = "fixed z-50";
      const r = sheet.getBoundingClientRect();
      Object.assign(tip.style, {
        left: `${r.left + 10}px`,
        top: `${r.top + r.height / 2}px`,
        width: "40px",
        height: "20px",
      });
      document.body.appendChild(tip);
      const hit = document.elementFromPoint(r.left + 20, r.top + r.height / 2 + 10);
      tip.remove();
      return hit === tip;
    });
    expect(tooltipOnTop).toBe(false);
  });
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

  test("Tab stays inside a hooks trust confirm opened over the wizard", async ({ page }) => {
    let refused = false;
    await startWizard(page, {
      onCreate: async (_body, route) => {
        if (refused) return undefined;
        refused = true;
        await route.fulfill({
          status: 403,
          json: {
            error: "hooks_need_trust",
            message: "trust",
            on_create: ["make setup"],
            on_launch: [],
            on_destroy: [],
          },
        });
        return true;
      },
    });
    await launch(page);
    await expect(page.getByTestId("hooks-trust-dialog")).toBeVisible();
    const insideConfirm = () =>
      page.evaluate(() => !!document.activeElement?.closest('[data-testid="hooks-trust-dialog"]'));
    for (const key of ["Tab", "Tab", "Tab", "Shift+Tab", "Shift+Tab", "Shift+Tab"]) {
      await page.keyboard.press(key);
      expect(await insideConfirm()).toBe(true);
    }
  });
});

test.describe("companion extension offer", () => {
  const OFFER = {
    plugin_id: "dev.example.greeter",
    plugin_version: "1.0.0",
    tool: "claude",
    display_name: "Claude",
    targets: [
      "/home/somebody/.config/claude/agent/extensions/session-id.js",
      "/home/somebody/.config/claude/agent/extensions/status.js",
    ],
    is_update: false,
  };

  /** Holds the clock once the form is ready, so the moment the offer ignores answers ends only when a test ends it. */
  async function startWithOffer(page: Page, viewport?: { width: number; height: number }) {
    const answers: string[] = [];
    await page.clock.install();
    const created = await startWizard(page);
    if (viewport) await page.setViewportSize(viewport);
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
    const targets = Array.from({ length: 12 }, (_, i) => `/home/somebody/.config/claude/agent/extensions/part-${i}.js`);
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

  for (const focus of ["Skip", "the page"]) {
    test(`Escape with focus on ${focus} skips and still creates the session`, async ({ page }) => {
      const { answers, created, launchButton, dialog } = await startWithOffer(page);
      await launchButton.click();
      await expect(dialog.getByRole("button", { name: "Skip" })).toBeFocused();
      if (focus === "the page") await dialog.getByText("Files AoE writes:").click();
      await page.keyboard.press("Escape");
      await page.clock.runFor(700);
      await expect(dialog).toBeVisible();
      await expect(wizard(page)).toBeVisible();
      await page.keyboard.press("Escape");
      await expect.poll(() => created.length).toBe(1);
      expect(answers).toEqual(["skip"]);
    });
  }

  for (const [name, viewport] of [
    ["desktop", { width: 1280, height: 900 }],
    ["phone", { width: 390, height: 844 }],
  ] as const) {
    test(`a double click on Launch decides nothing and the file names show in full (${name})`, async ({ page }) => {
      const { answers, created, launchButton, dialog } = await startWithOffer(page, viewport);
      const box = (await launchButton.boundingBox())!;
      const [x, y] = [box.x + box.width * 0.75, box.y + box.height / 2];
      await page.mouse.click(x, y);
      await expect(dialog).toBeVisible();
      await page.mouse.click(x, y);
      await page.clock.runFor(700);
      await expect(dialog).toBeVisible();
      expect(answers).toEqual([]);

      const files = dialog.getByTestId("agent-extension-targets").getByRole("listitem");
      await expect(files).toHaveText(OFFER.targets);
      for (const file of await files.all()) {
        expect(await file.evaluate((el) => el.scrollWidth <= el.clientWidth)).toBe(true);
      }
      await dialog.getByTestId("agent-extension-proceed").click();
      await expect.poll(() => created.length).toBe(1);
      expect(answers).toEqual(["install"]);
    });
  }
});

test.describe("panels focus their first field", () => {
  test("Worktree focuses the branch name, Sandbox the image, Agent the selected agent", async ({ page }) => {
    await startWizard(page, {
      docker: true,
      settings: { worktree: { enabled: true }, sandbox: { enabled_by_default: true } },
    });
    const w = wizard(page);
    await openPanel(page, "Worktree");
    await expect(w.getByPlaceholder(BRANCH_PLACEHOLDER)).toBeFocused();
    await closePanel(page);
    await openPanel(page, "Sandbox");
    await expect(w.getByLabel("Container image")).toBeFocused();
    await closePanel(page);
    await openPanel(page, "Agent");
    await expect(w.getByRole("button", { name: "claude", exact: true })).toBeFocused();
  });
});

test.describe("create progress", () => {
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

test.describe("mobile", () => {
  test.use({ hasTouch: true, isMobile: true, viewport: { width: 390, height: 844 } });

  test("opening starts focus inside the wizard, on Close, without a field", async ({ page }) => {
    await mockWizardApis(page);
    await page.goto("/");
    await expect(page.getByTestId("sidebar-session-row").first()).toBeAttached();
    await openWizard(page);
    await expect(wizard(page).getByRole("button", { name: "Close" })).toBeFocused();
  });

  test("the wizard is a bottom sheet sized to its rows, with Launch right under them", async ({ page }) => {
    // The sheet as it opens, with More options folded.
    await mockWizardApis(page);
    await page.goto("/");
    // The `n` shortcut is live once the dashboard has loaded its sessions.
    await expect(page.getByTestId("sidebar-session-row").first()).toBeAttached();
    await openWizard(page);
    await selectProject(page, "/tmp/example");
    const w = wizard(page);
    const viewport = page.viewportSize()!;
    const box = (await w.boundingBox())!;
    expect(Math.round(box.y + box.height)).toBe(viewport.height);
    expect(box.height).toBeLessThan(viewport.height * 0.9);
    const launchBtn = w.getByRole("button", { name: /Launch session/ });
    await expect(launchBtn).toBeInViewport();
    await expect(launchBtn).not.toContainText("Enter");
    // No dead band between the last row and Launch.
    const lastRow = (await w.getByTestId("wizard-more-options").boundingBox())!;
    const launch = (await launchBtn.boundingBox())!;
    expect(launch.y - (lastRow.y + lastRow.height)).toBeLessThan(80);
  });

  test("a long panel grows the sheet and scrolls instead of overflowing", async ({ page }) => {
    await mockWizardApis(page, {
      projects: Array.from({ length: 30 }, (_, i) => ({ name: `proj-${i}`, path: `/tmp/proj-${i}`, scope: "global" })),
    });
    await page.goto("/");
    await expect(page.getByTestId("sidebar-session-row").first()).toBeAttached();
    await openWizard(page);
    await openPanel(page, "Project");
    const box = (await wizard(page).boundingBox())!;
    expect(box.y).toBeGreaterThanOrEqual(0);
    await expect(wizard(page).getByRole("button", { name: "Done" })).toBeInViewport();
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
    // A non-default tool, so a broken restore cannot pass via the claude fallback.
    const created = await startWizard(page, {
      agents: [CLAUDE_AGENT, { ...CLAUDE_AGENT, name: "codex", binary: "codex" }],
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
          session: { yolo_mode_default: true, default_tool: "claude" },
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

  test("at 375px, the Profile row shows the served Profile's whole name", async ({ page }) => {
    await startWizard(page, {
      servedProfile: "client-work",
      profiles: [
        { name: "default", is_default: true },
        { name: "client-work", is_default: false },
      ],
    });
    await page.setViewportSize({ width: 375, height: 812 });
    const value = wizard(page).getByText("Server default (client-work)");
    await expect(value).toBeVisible();
    expect(await value.evaluate((el) => el.scrollWidth - el.clientWidth)).toBe(0);
  });

  test("sandbox toggle is disabled when Docker is not running", async ({ page }) => {
    await startWizard(page);
    await showMoreOptions(page);
    await expect(switchNamed(page, "Run in a safe container")).toBeDisabled();
    await expect(wizard(page).getByTestId("wizard-sandbox-row")).toContainText("Docker is not running");
  });

  test("a custom agent's locked Yolo mode follows the profile the session is created in", async ({ page }) => {
    // Alpha's wrapper runs an always-Yolo base; Beta's runs one that asks first.
    const wrapper = (always_yolo: boolean) => ({
      ...CLAUDE_AGENT,
      name: "wrapper",
      kind: "custom",
      always_yolo,
      acp_always_yolo: always_yolo,
    });
    const agentsProfiles: string[] = [];
    page.on("request", (req) => {
      const url = new URL(req.url());
      if (url.pathname === "/api/agents") agentsProfiles.push(url.searchParams.get("profile") ?? "");
    });
    const created = await startWizard(page, {
      servedProfile: "Alpha",
      profiles: [
        { name: "Alpha", is_default: true },
        { name: "Beta", is_default: false },
      ],
      profileSettings: {
        Alpha: { session: { yolo_mode_default: false, default_tool: "wrapper" } },
        Beta: { session: { yolo_mode_default: false, default_tool: "wrapper" } },
      },
      profileAgents: { Alpha: [CLAUDE_AGENT, wrapper(true)], Beta: [CLAUDE_AGENT, wrapper(false)] },
    });
    await showMoreOptions(page);
    const yoloRow = wizard(page).getByTestId("wizard-yolo-row");
    await expect(yoloRow).toContainText("always on for wrapper");
    await expect(switchNamed(page, "Yolo mode")).toBeDisabled();

    await openPanel(page, "Profile");
    await wizard(page).getByRole("radio", { name: /Beta/ }).click();
    await expect.poll(() => agentsProfiles).toContain("Beta");
    await expect(yoloRow).toContainText("asks before running commands");
    await expect(switchNamed(page, "Yolo mode")).toBeEnabled();
    await expect(switchNamed(page, "Yolo mode")).toHaveAttribute("aria-checked", "false");
    await launch(page);
    await expect.poll(() => created[0]).toMatchObject({ profile: "Beta", tool: "wrapper", yolo_mode: false });
  });

  test("a custom agent with its own adapter locks Yolo mode only in Terminal view", async ({ page }) => {
    // Its structured session runs its own adapter, which asks; its terminal session runs the Pi CLI, which never does.
    const ownPi = {
      ...CLAUDE_AGENT,
      name: "own-pi",
      kind: "custom",
      acp_capable: true,
      always_yolo: true,
      acp_always_yolo: false,
    };
    const created = await startWizard(page, {
      settings: { session: { yolo_mode_default: false, default_tool: "own-pi" } },
      agents: [CLAUDE_AGENT, ownPi],
    });
    await showMoreOptions(page);
    const w = wizard(page);
    const yoloRow = w.getByTestId("wizard-yolo-row");
    const yolo = switchNamed(page, "Yolo mode");
    await expect(w.getByTestId("wizard-agent-row")).toContainText("own-pi");
    await expect(w.getByRole("radio", { name: "Structured view" })).toHaveAttribute("aria-checked", "true");
    await expect(yoloRow).toContainText("asks before running commands");
    await expect(yolo).toBeEnabled();

    await w.getByRole("radio", { name: "Terminal view" }).click();
    await expect(yoloRow).toContainText("always on for own-pi");
    await expect(yolo).toBeDisabled();
    await expect(yolo).toHaveAttribute("aria-checked", "true");

    await w.getByRole("radio", { name: "Structured view" }).click();
    await expect(yoloRow).toContainText("asks before running commands");
    await expect(yolo).toHaveAttribute("aria-checked", "false");

    await w.getByRole("radio", { name: "Terminal view" }).click();
    await launch(page);
    // The wizard sends the user's value; the Daemon forces Yolo mode for the terminal session.
    await expect.poll(() => created[0]).toMatchObject({ tool: "own-pi", view: "terminal", yolo_mode: false });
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
        { ...CLAUDE_AGENT, kind: "builtin", installed: false, install_hint: "install claude" },
        { ...CLAUDE_AGENT, name: "remote-helper", kind: "custom", binary: hidden[0], acp_capable: false },
      ],
    });
    await showMoreOptions(page);
    const w = wizard(page);
    await openPanel(page, "Agent");
    await expect(w.getByText("No agents installed")).toHaveCount(0);
    await expect(w.getByRole("button", { name: /remote-helper/ })).toContainText("Custom");
    // Anchored: the recent-project row's label also mentions the seed's claude tool.
    await expect(w.getByRole("button", { name: /^claude/ })).toHaveCount(0);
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

  test("in a list taller than the popup, the highlighted row stays in view", async ({ page }) => {
    const many = Array.from({ length: 20 }, (_, i) => ({
      path: `team/g${String(i + 1).padStart(2, "0")}`,
      session_count: 1,
    }));
    await startWizard(page, { groups: many });
    await showMoreOptions(page);
    const w = wizard(page);
    const field = w.getByRole("combobox", { name: "Group" });
    await field.click();
    await field.fill("team/");
    const list = w.getByRole("listbox", { name: "Groups" });
    const inView = async (name: string) => {
      const row = (await w.getByRole("option", { name }).boundingBox())!;
      const box = (await list.boundingBox())!;
      return row.y >= box.y - 1 && row.y + row.height <= box.y + box.height + 1;
    };
    // The default create row is last, past the popup's height.
    await expect(w.getByRole("option", { name: 'Create group "team/"' })).toHaveAttribute("aria-selected", "true");
    await expect.poll(() => inView('Create group "team/"')).toBe(true);
    for (let i = 0; i < 20; i++) await page.keyboard.press("ArrowUp");
    await expect(w.getByRole("option", { name: "team/g01 · 1 session" })).toHaveAttribute("aria-selected", "true");
    await expect.poll(() => inView("team/g01 · 1 session")).toBe(true);
  });

  test("Groups that load after typing keep the highlighted create row in view", async ({ page }) => {
    const many = Array.from({ length: 20 }, (_, i) => ({
      path: `team/g${String(i + 1).padStart(2, "0")}`,
      session_count: 1,
    }));
    await mockWizardApis(page);
    // Registered last, so it answers `/api/groups` instead of the helper, once released.
    let release: () => void = () => {};
    const held = new Promise<void>((resolve) => (release = resolve));
    await page.route("**/api/groups**", async (r) => {
      await held;
      await r.fulfill({ json: many });
    });
    await page.setViewportSize({ width: 1280, height: 900 });
    await page.goto("/");
    await openWizard(page);
    await showMoreOptions(page);
    await selectProject(page, "/tmp/example");
    const w = wizard(page);
    const field = w.getByRole("combobox", { name: "Group" });
    await field.click();
    await field.fill("team/");
    const create = w.getByRole("option", { name: 'Create group "team/"' });
    await expect(create).toHaveAttribute("aria-selected", "true");
    release();
    const list = w.getByRole("listbox", { name: "Groups" });
    await expect(list.getByRole("option")).toHaveCount(21);
    await expect(create).toHaveAttribute("aria-selected", "true");
    await expect
      .poll(async () => {
        const row = (await create.boundingBox())!;
        const box = (await list.boundingBox())!;
        return row.y >= box.y - 1 && row.y + row.height <= box.y + box.height + 1;
      })
      .toBe(true);
  });

  test.describe("at 375px", () => {
    test.use({ viewport: { width: 375, height: 812 } });

    test("with the keyboard up, the list fits the room left", async ({ page }) => {
      await startWizard(page, { groups: GROUPS });
      await showMoreOptions(page);
      const w = wizard(page);
      const field = w.getByRole("combobox", { name: "Group" });
      // A short viewport stands in for the on-screen keyboard, leaving under 96px on either side.
      await page.setViewportSize({ width: 375, height: 260 });
      await field.evaluate((el) => el.scrollIntoView({ block: "start" }));
      await field.click();
      const popup = w.getByTestId("group-combobox-popup");
      await expect(popup).toBeVisible();
      const popupBox = (await popup.boundingBox())!;
      const areaBox = (await w.locator("[data-wizard-scroll]").boundingBox())!;
      expect(popupBox.y).toBeGreaterThanOrEqual(areaBox.y - 1);
      expect(popupBox.y + popupBox.height).toBeLessThanOrEqual(Math.min(areaBox.y + areaBox.height, 260) + 1);
      // The capped popup still shows a whole option, and it can be picked.
      const option = w.getByRole("option").first();
      const optionBox = (await option.boundingBox())!;
      const listBox = (await w.getByRole("listbox", { name: "Groups" }).boundingBox())!;
      expect(optionBox.height).toBeGreaterThanOrEqual(43);
      expect(optionBox.y).toBeGreaterThanOrEqual(listBox.y - 1);
      expect(optionBox.y + optionBox.height).toBeLessThanOrEqual(listBox.y + listBox.height + 1);
      await option.click();
      await expect(field).toHaveValue("client");
    });

    test("the list opens upward inside the sheet, with 44px rows", async ({ page }) => {
      await startWizard(page, { groups: GROUPS });
      await showMoreOptions(page);
      await page.setViewportSize({ width: 375, height: 812 });
      const w = wizard(page);
      const field = w.getByRole("combobox", { name: "Group" });
      await field.click();
      const popup = w.getByTestId("group-combobox-popup");
      await expect(popup).toBeVisible();
      const fieldBox = (await field.boundingBox())!;
      const popupBox = (await popup.boundingBox())!;
      const areaBox = (await w.locator("[data-wizard-scroll]").boundingBox())!;
      expect(popupBox.y + popupBox.height).toBeLessThanOrEqual(fieldBox.y + 1);
      expect(popupBox.y).toBeGreaterThanOrEqual(areaBox.y - 1);
      const row = (await w.getByRole("option").first().boundingBox())!;
      expect(row.height).toBeGreaterThanOrEqual(44);
    });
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

  test.describe("at 375px", () => {
    test.use({ viewport: { width: 375, height: 812 } });

    test("the summary wraps under the label and segments, with nothing cut off", async ({ page }) => {
      await startWizard(page);
      await showMoreOptions(page);
      await page.setViewportSize({ width: 375, height: 812 });
      const row = wizard(page).getByTestId("wizard-view-row");
      const label = (await row.getByText("View", { exact: true }).boundingBox())!;
      const segments = (await row.getByRole("radiogroup").boundingBox())!;
      const summary = row.getByText("plan, tool calls and diffs as cards");
      const summaryBox = (await summary.boundingBox())!;
      // Label and segments share the first line; the summary starts below them.
      expect(Math.abs(label.y + label.height / 2 - (segments.y + segments.height / 2))).toBeLessThan(6);
      expect(summaryBox.y).toBeGreaterThanOrEqual(segments.y + segments.height - 1);
      expect((await row.boundingBox())!.height).toBeGreaterThanOrEqual(44);
      // Nothing is truncated or pushed sideways.
      expect(await summary.evaluate((el) => el.scrollWidth <= el.clientWidth)).toBe(true);
      const overflow = await page.evaluate(
        () => document.documentElement.scrollWidth - document.documentElement.clientWidth,
      );
      expect(overflow).toBeLessThanOrEqual(0);
    });
  });

  // The reason and its fix wrap on their own line under the row, inside the dialog, with nothing cut off (#5999).
  const INSTALL = "npm install --global @agentclientprotocol/claude-agent-acp@latest --prefer-online --no-fund";
  for (const width of [1280, 375]) {
    test.describe(`at ${width}px, an unavailable Structured view`, () => {
      const fits = async (page: import("@playwright/test").Page, fix?: import("@playwright/test").Locator) => {
        const row = wizard(page).getByTestId("wizard-view-row");
        const reason = row.getByTestId("wizard-structured-reason");
        const segments = (await row.getByRole("radiogroup").boundingBox())!;
        const dialog = (await wizard(page).boundingBox())!;
        const box = (await reason.boundingBox())!;
        expect(box.y).toBeGreaterThanOrEqual(segments.y + segments.height - 1);
        expect(box.x + box.width).toBeLessThanOrEqual(dialog.x + dialog.width);
        if (fix) {
          await expect(fix).toBeInViewport();
          if (width < 768) expect((await fix.boundingBox())!.height).toBeGreaterThanOrEqual(44);
        }
        // Nothing inside is cut off, so the sentence and an open command show in full.
        const clipped = await reason.evaluate((el) =>
          [el, ...el.querySelectorAll("*")]
            .filter((e) => e.clientWidth > 0)
            .filter((e) => e.scrollWidth > e.clientWidth + 1 || e.scrollHeight > e.clientHeight + 1)
            .map((e) => e.textContent),
        );
        expect(clipped, "nothing in the reason is cut off").toEqual([]);
        const overflow = await page.evaluate(
          () => document.documentElement.scrollWidth - document.documentElement.clientWidth,
        );
        expect(overflow).toBeLessThanOrEqual(0);
      };

      test("not allowed: the reason and Change in Settings fit", async ({ page }) => {
        await startWizard(page, { agents: [{ ...CLAUDE_AGENT, display_name: "Claude Code", acp_allowed: false }] });
        await showMoreOptions(page);
        // startWizard opens at 1280px.
        await page.setViewportSize({ width, height: 812 });
        const reason = wizard(page).getByTestId("wizard-structured-reason");
        await expect(reason).toContainText("Structured view isn't allowed for Claude Code on this machine.");
        await fits(page, reason.getByRole("button", { name: "Change in Settings" }));

        // The link opens Settings on the Allowed Agents field, in its Advanced fold.
        await page.route("**/api/settings/schema", (r) =>
          r.fulfill({
            json: [
              {
                section: "acp",
                field: "allowed_agents",
                label: "Allowed Agents",
                category: "acp",
                description: "",
                widget: { kind: "list" },
                advanced: true,
                profile_overridable: false,
                validation: { rule: "str_list" },
                web_write: { policy: "requires_elevation", reason: "restricts which coding agents a session may run" },
              },
            ],
          }),
        );
        await reason.getByRole("button", { name: "Change in Settings" }).click();
        await expect(page).toHaveURL(/\/settings\/defaults\?(.*&)?field=acp\.allowed_agents$/);
        await expect(page.locator('[data-settings-field="acp.allowed_agents"]')).toBeVisible();
      });

      test("adapter missing: the reason and the open install command fit", async ({ page }) => {
        const projectAgents = page.waitForResponse((r) => {
          const url = new URL(r.url());
          return url.pathname === "/api/agents" && url.searchParams.get("path") === "/tmp/example";
        });
        await startWizard(page, {
          agents: [
            {
              ...CLAUDE_AGENT,
              display_name: "Claude Code",
              acp_create_ready: false,
              acp_install_command: INSTALL,
            },
          ],
        });
        await showMoreOptions(page);
        await projectAgents;
        await page.setViewportSize({ width, height: 812 });
        const reason = wizard(page).getByTestId("wizard-structured-reason");
        await reason.getByRole("button", { name: "Show install command" }).click();
        await expect(reason.getByTestId("wizard-structured-install-command")).toHaveText(INSTALL);
        await fits(page, reason.getByRole("button", { name: "Hide install command" }));
        await expect(reason.getByRole("button", { name: "Copy" })).toBeInViewport();
      });

      test("a pinned adapter's Agent not ready: the doctor reason fits", async ({ page }) => {
        const projectAgents = page.waitForResponse((r) => {
          const url = new URL(r.url());
          return url.pathname === "/api/agents" && url.searchParams.get("path") === "/tmp/example";
        });
        await startWizard(page, {
          agents: [{ ...CLAUDE_AGENT, display_name: "Claude Code", acp_create_ready: false }],
        });
        await showMoreOptions(page);
        await projectAgents;
        await page.setViewportSize({ width, height: 812 });
        const reason = wizard(page).getByTestId("wizard-structured-reason");
        await expect(reason).toHaveText(
          "Claude Code isn't ready for Structured view where the Daemon runs. Run aoe acp doctor there to see why.",
        );
        await fits(page);
      });
    });
  }
});

test.describe("Sandbox row", () => {
  test.describe("at 375px", () => {
    test.use({ viewport: { width: 375, height: 812 } });

    // The two longest statuses are wider than the row's 129px summary on their own (#5626 review).
    const states: Array<[string, Record<string, unknown>]> = [
      ["Update available", { state: "available", remote_digest: "sha256:b" }],
      ["Couldn't check for updates", { state: "check_failed", error: "registry unreachable" }],
      ["Update status unknown", { state: "unknown", reason: "no_digest" }],
    ];
    for (const [label, reply] of states) {
      test(`leads with "${label}", kept whole while only the image truncates`, async ({ page }) => {
        const image = "ghcr.io/example-org/a-long-sandbox-image-name-for-narrow-screens:2026.11.12";
        const asked: string[] = [];
        await page.route("**/api/sandbox/image-status**", (r) => {
          asked.push(new URL(r.request().url()).search);
          return r.fulfill({ json: { image, pull: { state: "idle" }, ...reply } });
        });
        await startWizard(page, {
          docker: true,
          settings: { sandbox: { enabled_by_default: true, default_image: image } },
        });
        await showMoreOptions(page);
        await page.setViewportSize({ width: 375, height: 812 });
        const row = wizard(page).getByTestId("wizard-sandbox-row");
        const status = row.getByTestId("sandbox-image-status");
        await expect(status).toContainText(label);
        // The banner polls the default image too; the wizard asks for its own, fresh, for its profile.
        expect(asked).toContain(`?${new URLSearchParams({ image, profile: "default", fresh: "true" })}`);
        const fit = await status.evaluate((el) => {
          // SwitchRow's summary truncates, so its box clips whatever overflows it.
          let clip = el.parentElement;
          while (clip && getComputedStyle(clip).overflowX === "visible") clip = clip.parentElement;
          const s = el.getBoundingClientRect();
          const c = clip!.getBoundingClientRect();
          return {
            own: el.scrollWidth <= el.clientWidth,
            inside: s.left >= c.left - 0.5 && s.right <= c.right + 0.5 && s.bottom <= c.bottom + 0.5,
          };
        });
        expect(fit).toEqual({ own: true, inside: true });
        expect(await row.getByText(image).evaluate((el) => el.scrollWidth > el.clientWidth)).toBe(true);
        const overflow = await page.evaluate(
          () => document.documentElement.scrollWidth - document.documentElement.clientWidth,
        );
        expect(overflow).toBeLessThanOrEqual(0);
      });
    }
  });

  for (const width of [375, 1280]) {
    test(`pulls the latest image first, and a failed pull relaunches with both in view, at ${width}px`, async ({
      page,
    }) => {
      const image = "ghcr.io/example-org/sandbox:2026.11";
      await page.route("**/api/sandbox/image-status**", (r) =>
        r.fulfill({
          json: {
            image,
            state: "available",
            remote_digest: "sha256:b",
            pull: { state: "idle" },
            dismissed: false,
            pull_blocked: null,
            pull_command: `docker pull ${image}`,
          },
        }),
      );
      await page.route("**/api/sandbox/volume-ignores-preview**", (r) =>
        r.fulfill({ json: { acknowledged: true, globs: [] } }),
      );
      await page.route("**/api/sessions/create-progress/**", (r) =>
        r.fulfill({ json: { stage: "pulling_image", hook: null, output: [] } }),
      );
      let release!: () => void;
      const held = new Promise<void>((resolve) => (release = resolve));
      const created = await startWizard(page, {
        docker: true,
        settings: { sandbox: { enabled_by_default: true, default_image: image } },
        onCreate: async (_body, route) => {
          if (created.length > 1) return undefined;
          await held;
          await route.fulfill({
            status: 400,
            json: {
              error: "sandbox_image_update_failed",
              message: `Couldn't pull the latest Sandbox image ${image}.`,
              stage: "pulling_image",
              reference: "3f9c1a2b-77d0-4e0b-9b1f-0d3b5c2a11a1",
            },
          });
          return true;
        },
      });
      await showMoreOptions(page);
      await page.setViewportSize({ width, height: width === 375 ? 812 : 800 });
      const w = wizard(page);
      const box = w.getByRole("checkbox", { name: "Pull latest image first" });
      await expect(box).toBeChecked();
      // More options can push it below a phone's fold; it only has to be reachable.
      await box.scrollIntoViewIfNeeded();
      await expect(box).toBeInViewport();
      await launch(page);

      await expect(w.getByText("Creating session...")).toBeVisible();
      // The button changes as the request starts, before it reaches the route that records it.
      await expect.poll(() => created[0]?.pull_latest_image).toBe(true);
      release();

      const failure = w.getByRole("alert").filter({ hasText: "Couldn't pull the latest image" });
      await expect(failure).toContainText("The session wasn't created.");
      const relaunch = failure.getByRole("button", { name: "Launch with current image" });
      await expect(relaunch).toBeInViewport();
      // The failure box grows the footer; the box it blames stays readable above it.
      await expect(w.getByTestId("wizard-pull-latest")).toBeInViewport({ ratio: 1 });
      const overflow = await page.evaluate(
        () => document.documentElement.scrollWidth - document.documentElement.clientWidth,
      );
      expect(overflow).toBeLessThanOrEqual(0);

      await relaunch.click();
      await expect.poll(() => created.length).toBe(2);
      expect(created[1]!.pull_latest_image).toBeUndefined();
      expect(created[1]!.sandbox).toBe(true);
      expect(created[1]!.idempotency_key).not.toBe(created[0]!.idempotency_key);
    });
  }

  // The longest cue and status together are wider than the md+ modal's 256px summary.
  for (const width of [1280, 375]) {
    test(`a pull failure's cue shares the status's line, with the image still shown, at ${width}px`, async ({
      page,
    }) => {
      const image = "ghcr.io/example-org/a-long-sandbox-image-name-for-narrow-screens:2026.11.12";
      await page.route("**/api/sandbox/image-status**", (r) =>
        r.fulfill({ json: { image, state: "check_failed", error: "registry unreachable", pull: { state: "idle" } } }),
      );
      await page.route("**/api/sandbox/volume-ignores-preview**", (r) =>
        r.fulfill({ json: { acknowledged: true, globs: [] } }),
      );
      await startWizard(page, {
        docker: true,
        settings: { sandbox: { enabled_by_default: true, default_image: image } },
        onCreate: (_body, route) =>
          route
            .fulfill({
              status: 400,
              json: { error: "sandbox_image_pull_failed", message: "Pull refused.", stage: "pulling_image" },
            })
            .then(() => true),
      });
      await page.setViewportSize({ width, height: width < 768 ? 812 : 900 });
      await launch(page);
      const row = wizard(page).getByTestId("wizard-sandbox-row");
      const cue = row.getByText("image pull failed");
      await expect(cue).toBeVisible();
      const status = row.getByTestId("sandbox-image-status");
      await expect(status).toContainText("Couldn't check for updates");
      // On one line: the inline cue's box may sit a pixel off its block parent's.
      expect(Math.abs((await cue.boundingBox())!.y - (await status.boundingBox())!.y)).toBeLessThanOrEqual(1);
      const fit = await status.evaluate((el) => {
        let clip = el.parentElement;
        while (clip && getComputedStyle(clip).overflowX === "visible") clip = clip.parentElement;
        const c = clip!.getBoundingClientRect();
        const inside = (r: DOMRect) =>
          r.width > 0 && r.left >= c.left - 0.5 && r.right <= c.right + 0.5 && r.bottom <= c.bottom + 0.5;
        return {
          status: inside(el.getBoundingClientRect()),
          image: inside(el.nextElementSibling!.getBoundingClientRect()),
        };
      });
      expect(fit).toEqual({ status: true, image: true });
    });
  }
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

  test("at 375px, Launch without Sandbox with no host adapter stops on the View row, focused and in view", async ({
    page,
  }) => {
    await page.route("**/api/sandbox/volume-ignores-preview**", (r) =>
      r.fulfill({ json: { acknowledged: true, globs: [] } }),
    );
    // The gate reads `acp_create_ready` only once the debounced fetch for the selected project answers.
    const projectAgents = page.waitForResponse((r) => {
      const url = new URL(r.url());
      return url.pathname === "/api/agents" && url.searchParams.get("path") === "/tmp/example";
    });
    const created = await startWizard(page, {
      docker: true,
      settings: { sandbox: { enabled_by_default: true } },
      agents: [{ ...CLAUDE_AGENT, acp_create_ready: false }],
      onCreate: (_body, route) =>
        route
          .fulfill({
            status: 400,
            json: {
              error: "sandbox_unavailable",
              message: "Docker isn't running, so the Sandbox can't start. Start Docker, then try again.",
              stage: "starting_container",
            },
          })
          .then(() => true),
    });
    await projectAgents;
    await page.setViewportSize({ width: 375, height: 600 });
    const w = wizard(page);
    await launch(page);
    await w.getByRole("button", { name: "Launch without Sandbox" }).click();

    const terminal = w.getByRole("radiogroup", { name: "View" }).getByRole("radio", { name: "Terminal view" });
    await expect(terminal).toBeFocused();
    await expect(terminal).toBeInViewport();
    await expect(w.getByTestId("wizard-structured-reason")).toContainText(
      "isn't ready for Structured view where the Daemon runs.",
    );
    await expect(switchNamed(page, "Run in a safe container")).toHaveAttribute("aria-checked", "false");
    expect(created).toHaveLength(1);
    expect(created[0]!.view).toBe("structured");
  });

  test("at 375px, a failed hook offers Create without setup, which sends the skip and closes on a 201", async ({
    page,
  }) => {
    let refusals = 0;
    const created = await startWizard(page, {
      onCreate: (_body, route) =>
        (refusals++ === 0
          ? route.fulfill({
              status: 400,
              json: {
                error: "hook_failed",
                message: "An on_create hook exited with code 1.",
                stage: "running_hooks",
              },
            })
          : route.fulfill({ status: 201, json: { id: "new-session", created_without_setup: true } })
        ).then(() => true),
    });
    await page.setViewportSize({ width: 375, height: 812 });
    await launch(page);

    const box = wizard(page).getByRole("alert").filter({ hasText: "An on_create hook failed" });
    await expect(box.getByRole("button", { name: "Try again" })).toBeInViewport();
    const skip = box.getByRole("button", { name: "Create without setup" });
    await expect(skip).toBeInViewport();
    const overflow = await page.evaluate(
      () => document.documentElement.scrollWidth - document.documentElement.clientWidth,
    );
    expect(overflow).toBeLessThanOrEqual(0);

    await skip.click();
    await expect.poll(() => created.length).toBe(2);
    expect(created[0]!.skip_on_create).toBeUndefined();
    expect(created[1]!.skip_on_create).toBe(true);
    expect(created[1]!.idempotency_key).not.toBe(created[0]!.idempotency_key);
    await expect(page.getByTestId("session-wizard")).toHaveCount(0);
    await expect(page).toHaveURL(/\/session\/new-session$/);
  });

  test("a background refusal's Reopen stays in view when the toasts overflow the column at 375px", async ({ page }) => {
    await page.route("**/api/sessions/create-progress/**", (r) => r.fulfill({ status: 404 }));
    let release!: () => void;
    const held = new Promise<void>((resolve) => (release = resolve));
    await startWizard(page, {
      onCreate: async (_body, route) => {
        await held;
        await route.fulfill({
          status: 400,
          json: { error: "hook_failed", message: "An on_create hook exited with code 1.", stage: "running_hooks" },
        });
        return true;
      },
    });
    // The Daemon names the Session, so the wizard opens it and the refusal arrives after it closed.
    await page.route("**/api/sessions/create-progress/**", (r) =>
      r.fulfill({ json: { stage: "running_hooks", hook: null, output: [], session_id: "held-session" } }),
    );
    await page.setViewportSize({ width: 375, height: 600 });
    await launch(page);
    await expect(wizard(page)).toHaveCount(0);
    await page.evaluate(() => {
      for (let i = 1; i <= 15; i++) {
        navigator.serviceWorker.dispatchEvent(
          new MessageEvent("message", { data: { type: "aoe-push", payload: { title: `Earlier notice ${i}` } } }),
        );
      }
    });
    release();

    const reopen = page.getByRole("button", { name: "Reopen" });
    await expect(reopen).toBeInViewport();
    const list = page.getByTestId("toast-list");
    expect(await list.evaluate((el) => el.scrollHeight > el.clientHeight)).toBe(true);
    // The oldest is still reachable by scrolling the column.
    await list.evaluate((el) => (el.scrollTop = 0));
    await expect(page.getByText("Earlier notice 1", { exact: true })).toBeInViewport();
  });
});
