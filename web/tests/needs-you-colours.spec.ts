// #7679: what needs you is counted in the unread colour, turning to the waiting colour when a Session waits; errors
// are counted in red. Every count reads at 4.5:1 on the sidebar. Checked in a dark and a light builtin, on a phone and
// a desktop, and the toggles' counts in a grey user palette.

import type { Locator, Page } from "@playwright/test";
import {
  configOptionsUpdated,
  mockAcpSession,
  openStructuredSession,
  toolCallStarted,
  usageUpdated,
} from "./helpers/acpMock";
import { mockSettingsApis, mockStaticApis } from "./helpers/apiMocks";
import { test, expect } from "./helpers/mockedTest";
import { sessionResponse } from "./helpers/sessions";
import { iPhone13 } from "./helpers/viewports";
import { MOCK_AGENT, openPanel, startWizard, wizard } from "./helpers/wizard";

// What resolved.rs projects for these builtins: the roles the counts use, and the surfaces and text around them.
const THEMES = {
  empire: {
    appearance: "dark",
    cssVars: {
      "--color-surface-950": "#080d17",
      "--color-surface-900": "#0f172a",
      "--color-surface-850": "#1b2335",
      "--color-surface-800": "#222a3b",
      "--color-surface-700": "#334155",
      "--color-status-waiting": "#fbbf24",
      "--color-status-waiting-text": "#fbbf24",
      "--color-status-unread": "#38bdf8",
      "--color-status-unread-text": "#38bdf8",
      "--color-status-unread-badge-text": "#38bdf8",
      "--color-status-error": "#ef4444",
      "--color-status-error-text": "#f15757",
      "--color-status-error-count": "#ef44441a",
      "--color-status-error-count-text": "#f15a5a",
      "--color-status-unread-count": "#38bdf81a",
      "--color-status-unread-count-text": "#38bdf8",
      "--color-status-waiting-count": "#fbbf2426",
      "--color-status-waiting-count-text": "#fbbf24",
      "--color-text-primary": "#e2e8f0",
      "--color-text-secondary": "#acb7c8",
      "--color-text-dim": "#8693a5",
    },
  },
  "catppuccin-latte": {
    appearance: "light",
    cssVars: {
      "--color-surface-950": "#e3e5e9",
      "--color-surface-900": "#eff1f5",
      "--color-surface-850": "#f5f6f9",
      "--color-surface-800": "#e8eaee",
      "--color-surface-700": "#bcc0cc",
      "--color-brand-600": "#fe833c",
      "--color-status-warning": "#fe640b",
      "--color-status-warning-text": "#9d3e07",
      "--color-status-waiting": "#da5609",
      "--color-status-waiting-text": "#943a06",
      "--color-status-unread": "#7287fd",
      "--color-status-unread-text": "#445198",
      "--color-status-unread-badge-text": "#445198",
      "--color-status-error": "#d20f39",
      "--color-status-error-text": "#ac0c2f",
      "--color-status-error-count": "#d20f391a",
      "--color-status-error-count-text": "#ac0c2f",
      "--color-status-unread-count": "#7287fd1a",
      "--color-status-unread-count-text": "#445198",
      "--color-status-waiting-count": "#da560926",
      "--color-status-waiting-count-text": "#943a06",
      "--color-brand-300": "#722d05",
      "--color-brand-500": "#fe640b",
      "--color-text-primary": "#2f3141",
      "--color-text-secondary": "#0f4c57",
      "--color-text-dim": "#5d5f67",
    },
  },
} as const;

const SESSIONS = [
  sessionResponse({ id: "plan", title: "Plan", project_path: "/repo/shop", status: "Waiting" }),
  sessionResponse({ id: "read", title: "Read", project_path: "/repo/shop", status: "Idle", unread: true }),
  sessionResponse({ id: "notes", title: "Notes", project_path: "/repo/docs", status: "Idle", unread: true }),
  sessionResponse({ id: "build", title: "Build", project_path: "/repo/ops", status: "Error" }),
];

const rgb = (hex: string) => `rgb(${[1, 3, 5].map((i) => parseInt(hex.slice(i, i + 2), 16)).join(", ")})`;

/** The element's text colour, and its contrast, opacity included, on the colour the page paints behind it: the colour
 *  most of the element's screenshot shows with its text hidden. */
const ink = async (el: Locator) => {
  await el.evaluate((n) => n.setAttribute("data-ink-probe", ""));
  const hide = await el.page().addStyleTag({
    content:
      "[data-ink-probe], [data-ink-probe] * { color: transparent !important; text-shadow: none !important; transition: none !important; }",
  });
  const shot = await el.screenshot({ animations: "disabled", caret: "hide" });
  await hide.evaluate((tag) => tag.remove());
  return el.evaluate(async (node, png) => {
    node.removeAttribute("data-ink-probe");
    const bytes = Uint8Array.from(atob(png), (c) => c.charCodeAt(0));
    const image = await createImageBitmap(new Blob([bytes], { type: "image/png" }));
    const ctx = new OffscreenCanvas(image.width, image.height).getContext("2d", { willReadFrequently: true })!;
    ctx.drawImage(image, 0, 0);
    const pixels = ctx.getImageData(0, 0, image.width, image.height).data;
    const seen = new Map<string, number>();
    for (let i = 0; i < pixels.length; i += 4) {
      const key = `rgb(${pixels[i]}, ${pixels[i + 1]}, ${pixels[i + 2]})`;
      seen.set(key, (seen.get(key) ?? 0) + 1);
    }
    const under = [...seen].reduce((a, b) => (b[1] > a[1] ? b : a))[0];
    // The text colour laid over that background, as the page lays it.
    const color = getComputedStyle(node).color;
    let opacity = 1;
    for (let n: Element | null = node; n; n = n.parentElement) opacity *= Number(getComputedStyle(n).opacity);
    ctx.clearRect(0, 0, 1, 1);
    for (const c of [under, color]) {
      ctx.fillStyle = c;
      ctx.fillRect(0, 0, 1, 1);
      ctx.globalAlpha = opacity;
    }
    const lum = (c: ArrayLike<number>) => {
      const [r, g, b] = Array.from(c)
        .slice(0, 3)
        .map((v) => (v / 255 <= 0.03928 ? v / 255 / 12.92 : ((v / 255 + 0.055) / 1.055) ** 2.4));
      return 0.2126 * r! + 0.7152 * g! + 0.0722 * b!;
    };
    const [a, b] = [lum(ctx.getImageData(0, 0, 1, 1).data), lum(under.match(/\d+/g)!.map(Number))];
    return { color, contrast: (Math.max(a, b) + 0.05) / (Math.min(a, b) + 0.05) };
  }, shot.toString("base64"));
};

/** Serves `vars` as the current theme and SESSIONS as the session list. */
const serveTheme =
  (name: string, appearance: string, vars: Record<string, string>) => async (page: import("@playwright/test").Page) => {
    await page.route("**/api/theme/current", (route) =>
      route.fulfill({
        json: {
          name,
          source: "builtin",
          appearance,
          web: { cssVars: vars },
          terminal: { cssVars: {} },
          syntax: { shikiTheme: "github-dark" },
        },
      }),
    );
    await page.route(/\/api\/sessions(\?.*)?$/, (route) =>
      route.fulfill({
        headers: { "aoe-runtime-epoch": "mock-runtime", "aoe-runtime-revision": "1" },
        json: { sessions: SESSIONS, workspace_ordering: [] },
      }),
    );
  };

for (const [name, theme] of Object.entries(THEMES)) {
  const vars = theme.cssVars;
  const serve = serveTheme(name, theme.appearance, vars);

  const expectGroupCounts = async (page: import("@playwright/test").Page) => {
    const header = (text: string) => page.getByTestId("sidebar-group-header").filter({ hasText: text });
    const count = (text: string) => header(text).getByTestId("sidebar-group-needs-you-badge");
    await expect(count("shop")).toHaveCSS("color", rgb(vars["--color-status-waiting-count-text"]));
    await expect(count("shop")).toContainText("2 need you · 1 waiting");
    expect((await ink(count("shop"))).contrast).toBeGreaterThanOrEqual(4.5);
    await expect(count("docs")).toHaveCSS("color", rgb(vars["--color-status-unread-count-text"]));
    expect((await ink(count("docs"))).contrast).toBeGreaterThanOrEqual(4.5);
    const errors = header("ops").getByTestId("sidebar-group-error-badge");
    await expect(errors).toHaveCSS("color", rgb(vars["--color-status-error-count-text"]));
    expect((await ink(errors)).contrast).toBeGreaterThanOrEqual(4.5);
    await expect(count("ops")).toHaveCount(0);
  };

  test.describe(name, () => {
    test("desktop: the group counts, and the sidebar toggle's badge in the unread colour", async ({ page }) => {
      await page.setViewportSize({ width: 1280, height: 800 });
      await serve(page);
      await page.goto("/");
      await expect(page.locator("html")).toHaveAttribute("data-theme", name);
      await expectGroupCounts(page);

      await page.getByRole("button", { name: "Toggle sidebar" }).click();
      const badge = page.getByTestId("topbar-needs-you-badge");
      await expect(badge).toHaveText("4");
      const { color, contrast } = await ink(badge);
      expect(color).toBe(rgb(vars["--color-status-unread-badge-text"]));
      expect(contrast).toBeGreaterThanOrEqual(4.5);
      await expect(page.getByRole("button", { name: "Toggle sidebar, 4 need you" })).toBeVisible();
    });

    test.describe("phone", () => {
      test.use(iPhone13);

      test("☰'s badge in the unread colour, and the group counts in the drawer", async ({ page }) => {
        await serve(page);
        await page.goto("/");
        await expect(page.locator("html")).toHaveAttribute("data-theme", name);
        const menu = page.getByTestId("topbar-menu");
        await expect(menu).toHaveAccessibleName("Show sessions, 4 need you");
        const badge = menu.locator("span[aria-hidden]").filter({ hasText: "4" });
        const { color, contrast } = await ink(badge);
        expect(color).toBe(rgb(vars["--color-status-unread-badge-text"]));
        expect(contrast).toBeGreaterThanOrEqual(4.5);

        await menu.click();
        await expectGroupCounts(page);
      });
    });
  });
}

const PLUGIN = {
  id: "acme.dev",
  name: "Dev plugin",
  version: "0.1.0",
  description: "",
  enabled: true,
  builtin: false,
  validation: "dev",
  source: null,
  icon: null,
  icon_asset_url: null,
  capabilities: [],
  ui_contributions: [],
  granted: true,
  needs_reapproval: true,
};

// #7116: each warning text measured in Latte, with how to reach it.
const WARNINGS: Record<string, (page: Page) => Promise<Locator[]>> = {
  "the debug badge and a warning strip's actions": async (page) => {
    const session = await mockAcpSession(page, {
      about: { read_only: false, build_flavor: "debug", acp_compaction_reminder: true },
      reducedState: { available_commands: [{ name: "compact", description: "Compact the context" }] },
      initialEvents: [usageUpdated({ used: 80, size: 100, cost: null })],
    });
    await openStructuredSession(page, session);
    return [
      page.getByLabel("Debug build", { exact: true }),
      page.getByRole("button", { name: "Compact now" }),
      page.getByRole("button", { name: "Dismiss compaction reminder" }),
    ];
  },
  "a plugin's approval pill": async (page) => {
    await mockStaticApis(page);
    await mockSettingsApis(page);
    await page.route("**/api/plugins", (route) => route.fulfill({ json: { plugins: [PLUGIN], load_errors: [] } }));
    await page.route("**/api/plugins/updates", (route) => route.fulfill({ json: { updates: [] } }));
    await page.goto("/settings/plugins");
    return [page.getByTestId("plugin-needs-approval-acme.dev")];
  },
  "the wizard's Deprecated badge": async (page) => {
    await startWizard(page, {
      agents: [{ ...MOCK_AGENT, lifecycle: { state: "deprecated", since: "2026-06-18", note: "", replacement: null } }],
    });
    await openPanel(page, "Agent");
    return [wizard(page).getByTestId("wizard-agent-deprecated-badge-mock-agent")];
  },
};

const MODE_TOOLS_ROW = "the mode, an approval's numbers, tool results, a row's labels and a full context";

// Texts whose fixed colour only reads in dark themes, so a light one needs its own.
const LIGHT_TEXTS: Record<string, (page: Page) => Promise<Locator[]>> = {
  "the notices above the message box and the context use": async (page) => {
    const session = await mockAcpSession(page, {
      initialEvents: [
        { PromptRejected: { text: "add the rain", reason: "agent_busy" } },
        { ModeSwitchFailed: { mode_id: "plan", reason: "mode not offered" } },
        { ConfigOptionSwitchFailed: { config_id: "model", value: "large", reason: "model refused" } },
        usageUpdated({ used: 80, size: 100, cost: null }),
      ],
    });
    await openStructuredSession(page, session);
    return [
      page.getByText("Rejected (1)"),
      page.getByText("add the rain"),
      page.getByText("prompt was not sent"),
      page.getByRole("button", { name: "Retry rejected prompt" }),
      page.getByText('Could not switch to mode "plan"'),
      page.getByText("mode not offered"),
      page.getByText("could not switch to large"),
      page.getByText("model refused"),
      page.getByRole("button", { name: "Dismiss notice" }),
      page.getByTestId("composer-usage"),
    ];
  },
  [MODE_TOOLS_ROW]: async (page) => {
    const tool = (id: string, name: string, kind: string, args: object, error = "") => [
      toolCallStarted({ id, name, kind, args_preview: JSON.stringify(args) }),
      { ToolCallCompleted: { tool_call_id: id, is_error: !!error, content: error } },
    ];
    const args_preview = JSON.stringify({ days: 5 });
    const session = await mockAcpSession(page, {
      agent: "claude",
      sessionFields: { monitor_active: true, rate_limit: { status: "limited", resets_at: null, kind: "usage" } },
      reducedState: {
        available_modes: [{ id: "bypassPermissions", name: "Bypass" }],
        current_mode_id: "bypassPermissions",
        pending_approvals: [
          { nonce: "n", destructive: true, tool_call: { id: "a", name: "report", kind: "other", args_preview } },
        ],
      },
      initialEvents: [
        ...tool("edit", "Edit", "edit", { file_path: "/a.md", old_string: "a", new_string: "b" }),
        ...tool("todo", "TodoWrite", "other", { todos: [{ content: "read the data", status: "completed" }] }),
        ...tool("bash", "Bash", "execute", { command: "make" }, "no rule to make"),
        usageUpdated({ used: 95, size: 100, cost: null }),
      ],
    });
    await openStructuredSession(page, session);
    return [
      page.getByRole("button", { name: "Bypass" }),
      page.getByText("5", { exact: true }),
      page.getByText("+1", { exact: true }),
      page.getByText("−1", { exact: true }),
      page.getByText("read the data"),
      page.getByText("tool failed"),
      page.locator("pre", { hasText: "no rule to make" }),
      page.getByLabel("Monitoring", { exact: true }),
      page.getByLabel("Rate-limited", { exact: true }),
      page.getByTestId("composer-usage"),
    ];
  },
  "the active choice in a model menu": async (page) => {
    const options = [{ value: "large", name: "Large" }];
    const model = { id: "model", name: "Model", category: "model", current_value: "large", options };
    await page.route("**/api/sessions/*/acp-default-model", (route) =>
      route.fulfill({ json: { profile: "default", agent_key: "claude", model: null, pinned: false } }),
    );
    await openStructuredSession(page, await mockAcpSession(page, { initialEvents: [configOptionsUpdated([model])] }));
    await page.getByTestId("config-option-model").click();
    return [page.getByText("Active", { exact: true })];
  },
};

for (const [what, open] of Object.entries({ ...WARNINGS, ...LIGHT_TEXTS })) {
  test(`Latte: ${what} can be read`, async ({ page }) => {
    const name = "catppuccin-latte";
    const { appearance, cssVars } = THEMES[name];
    await serveTheme(name, appearance, cssVars)(page);
    await page.setViewportSize({ width: 1280, height: 800 });
    const texts = await open(page);
    await expect(page.locator("html")).toHaveAttribute("data-theme", name);
    // Sample settled hover colors, not the resting colors at the start of a transition.
    await page.addStyleTag({ content: "* { transition: none !important; }" });
    for (const text of texts) {
      if (what in WARNINGS) await expect(text).toHaveCSS("color", rgb(cssVars["--color-status-warning-text"]));
      expect((await ink(text)).contrast).toBeGreaterThanOrEqual(4.5);
      // The pointer goes where the text is: a card's click layer may cover a pill, which `hover()` would wait out.
      const box = (await text.boundingBox())!;
      await page.mouse.move(box.x + box.width / 2, box.y + box.height / 2);
      expect((await ink(text)).contrast).toBeGreaterThanOrEqual(4.5);
      await page.mouse.move(0, 0);
    }
  });
}

// `aoe theme export light` writes `appearance = "light"`, which stays when only the background is made dark.
test("text reads on a dark background declared light", async ({ page }) => {
  await serveTheme("night", "light", {
    "--color-surface-900": "#14181f",
    "--color-surface-850": "#66696d",
    "--color-status-warning-text": "#f1e6e2",
  })(page);
  await page.setViewportSize({ width: 1280, height: 800 });
  const texts = (await LIGHT_TEXTS[MODE_TOOLS_ROW]!(page)).slice(-3);
  await expect(page.locator("html")).toHaveAttribute("data-theme-appearance", "light");
  await page.addStyleTag({ content: "* { transition: none !important; }" });
  for (const text of texts) expect((await ink(text)).contrast).toBeGreaterThanOrEqual(4.5);
});

// A user palette whose unread text stays white because no step reads on both its grey page and darker sidebar: at
// 4.17:1 on the toggles' page-coloured fill, so their counts take the token stepped for that fill (resolved.rs).
test.describe("a grey custom palette", () => {
  const vars = {
    "--color-surface-900": "#7c7c7c",
    "--color-status-unread": "#ffffff",
    "--color-status-unread-text": "#ffffff",
    "--color-status-unread-badge-text": "#0f0f0f",
  };
  const serve = serveTheme("grey", "dark", vars);

  test("desktop: the sidebar toggle's count reads on its fill", async ({ page }) => {
    await page.setViewportSize({ width: 1280, height: 800 });
    await serve(page);
    await page.goto("/");
    await expect(page.locator("html")).toHaveAttribute("data-theme", "grey");
    await page.getByRole("button", { name: "Toggle sidebar" }).click();
    const { color, contrast } = await ink(page.getByTestId("topbar-needs-you-badge"));
    expect([color, contrast >= 4.5]).toEqual([rgb("#0f0f0f"), true]);
  });

  test.describe("phone", () => {
    test.use(iPhone13);

    test("☰'s count reads on its fill", async ({ page }) => {
      await serve(page);
      await page.goto("/");
      await expect(page.locator("html")).toHaveAttribute("data-theme", "grey");
      const badge = page.getByTestId("topbar-menu").locator("span[aria-hidden]").filter({ hasText: "4" });
      const { color, contrast } = await ink(badge);
      expect([color, contrast >= 4.5]).toEqual([rgb("#0f0f0f"), true]);
    });
  });
});

// A grey projection cached by the previous release, without the count colours, while the theme request is held or fails.
for (const [when, answer] of [
  ["held", () => new Promise<void>(() => {})],
  ["failing", (route: import("@playwright/test").Route) => route.fulfill({ status: 503 })],
] as const) {
  test(`a previous-format cached grey palette, theme request ${when}: the counts read`, async ({ page }) => {
    await page.setViewportSize({ width: 1280, height: 800 });
    const cached = {
      "--color-surface-900": "#7c7c7c",
      "--color-status-unread": "#ffffff",
      "--color-status-unread-text": "#ffffff",
    };
    const theme = {
      name: "grey",
      source: "custom",
      appearance: "dark",
      web: { cssVars: cached },
      terminal: { cssVars: {} },
    };
    await page.addInitScript((t) => localStorage.setItem("aoe-resolved-theme", t), JSON.stringify(theme));
    await serveTheme("grey", "dark", {})(page);
    await page.unroute("**/api/theme/current");
    await page.route("**/api/theme/current", answer);
    await page.goto("/");
    await expect(page.locator("html")).toHaveAttribute("data-theme", "grey");
    const docs = page.getByTestId("sidebar-group-header").filter({ hasText: "docs" });
    expect((await ink(docs.getByTestId("sidebar-group-needs-you-badge"))).contrast).toBeGreaterThanOrEqual(4.5);
    await page.getByRole("button", { name: "Toggle sidebar" }).click();
    const { color, contrast } = await ink(page.getByTestId("topbar-needs-you-badge"));
    expect([color, contrast >= 4.5]).toEqual([rgb("#000000"), true]);
  });
}
