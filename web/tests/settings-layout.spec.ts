// Settings layout at 1440px: a section is two columns (240px heading, 640px rows) 920px wide, so every card on a page
// ends at one right edge, and with a mouse the config key never adds a line to a row, yet always has room to show its
// copy button. Across 768px, focus on the Back that closes Settings moves to the other layout's Back. On a phone a
// switch takes taps 44px tall. A unit picker, a zero switch go under their labels on a phone and beside them wider, a
// plain number stays beside, and all end at one edge with the number box whole. jsdom can't lay out, so this spec
// measures in a browser.

import { test, expect } from "./helpers/mockedTest";
import { mockSettingsApis } from "./helpers/apiMocks";
import { SETTINGS_GROUPS, TRASH_FIELDS } from "../src/lib/generated/settingsLayout";
import type { Locator, Page } from "@playwright/test";

const IDLE_SUMMARY = "A Structured view Session with no turn running for this long stops its Agent.";
const SCHEMA = [
  {
    section: "session",
    field: "yolo_mode_default",
    label: "Start in Yolo mode",
    widget: { kind: "toggle" },
    web_tab: "defaults",
    summary: "New Sessions approve the Agent's permission prompts on their own.",
  },
  {
    section: "acp",
    field: "auto_stop_idle_secs",
    label: "Stop Idle Structured view Sessions after",
    // A text control keeps the 240px cell these key-slot cases were measured against; a number's is 88px.
    widget: { kind: "text" },
    // Under Idle, not a Structured view heading, so the row keeps its "Structured view only" tag.
    web_tab: "idle-and-sleep",
    summary: IDLE_SUMMARY,
  },
  ...(
    [
      ["trash_retention_minutes", "Purge after", { unit: "minutes", zero: "forever" }],
      ["auto_stop_idle_secs", "Stop Idle Terminal view Sessions after", { unit: "seconds", zero: "off" }],
      ["session_id_poller_max_threads", "Conversation lookup threads", {}],
    ] as const
  ).map(([field, label, widget]) => ({
    section: "session",
    field,
    label,
    widget: { kind: "number", min: 0, ...widget },
    web_tab: "idle-and-sleep",
  })),
].map((d) => ({
  category: d.section,
  description: "",
  advanced: false,
  profile_overridable: false,
  validation: { rule: "none" },
  web_write: { policy: "allow" },
  ...d,
}));
const KEY_BAR = {
  ...SCHEMA[0]!,
  section: "web",
  field: "mobile_key_bar",
  label: "Key bar",
  web_tab: "terminal",
  web_only: true,
  summary: "The typing bar stays when the key row is hidden.",
  widget: {
    kind: "select",
    options: [
      {
        value: "always",
        label: "Always",
        description: "Show the key row even when the keyboard is closed",
      },
      {
        value: "keyboard",
        label: "Only with keyboard",
        description: "Show the key row while the keyboard is open",
      },
    ],
  },
};

const SETTINGS = () => ({
  session: { trash_retention_minutes: 1440, auto_stop_idle_secs: 0, session_id_poller_max_threads: 50 },
  acp: { auto_stop_idle_secs: "1h" },
});

async function open(page: Page, tab: string, first: string) {
  await page.route("**/api/passkeys", (r) => r.fulfill({ json: [] }));
  await mockSettingsApis(page, { schema: SCHEMA, settings: SETTINGS, about: () => ({ platform: "linux" }) });
  await page.goto(`/settings/${tab}`);
  await expect(page.getByText(first, { exact: true })).toBeVisible();
}

const box = async (l: Locator) => (await l.boundingBox())!;
const row = (page: Page, key: string) => page.locator(`[data-settings-field="${key}"]`);
test.use({ viewport: { width: 1440, height: 960 } });

test("every section is a 240px heading column beside 640px rows, and every card ends at one x", async ({ page }) => {
  const row = (section: string, field: string, label: string, advanced = false) => ({
    ...SCHEMA[0]!,
    ...{ section, field, label, advanced, web_tab: "idle-and-sleep", widget: { kind: "toggle" } },
  });
  const schema = [
    row("session", "auto_stop_idle_secs", "Stop Idle Terminal view Sessions after"),
    row("session", "prevent_sleep_when_active", "Keep the computer awake"),
    row("session", "prevent_sleep_idle_grace_minutes", "Let the computer sleep after", true),
  ];
  await page.route("**/api/passkeys", (r) => r.fulfill({ json: [] }));
  await mockSettingsApis(page, { schema, settings: () => ({ session: {} }) });
  await page.goto("/settings/idle-and-sleep");
  await page.getByRole("button", { name: /^Show 1 more setting/ }).click();
  const title = await box(page.getByRole("heading", { name: "Idle & sleep", level: 2 }));
  const sections = page.locator("[data-testid=settings-page] section");
  await expect(sections).toHaveCount(3);
  const rights = new Set<number>();
  for (const section of await sections.all()) {
    const heading = await box(section.getByRole("heading", { level: 3 }));
    const rows = await box(section.locator(".rounded-xl").first());
    expect(Math.round(heading.x - title.x)).toBe(0);
    expect(Math.round(rows.x - heading.x)).toBe(280);
    expect(Math.round(rows.width)).toBe(640);
    rights.add(Math.round(rows.x + rows.width));
  }
  expect(rights.size).toBe(1);
});

test("with a mouse the key sits after a long label's tag, adding no line before the summary", async ({ page }) => {
  await open(page, "idle-and-sleep", "Stop Idle Structured view Sessions after");
  const r = row(page, "acp.auto_stop_idle_secs");
  const tag = await box(r.getByText("Structured view only"));
  const key = await box(r.getByText("acp.auto_stop_idle_secs", { exact: true }));
  const summary = await box(r.getByText(IDLE_SUMMARY));
  expect(Math.abs(key.y + key.height / 2 - (tag.y + tag.height / 2))).toBeLessThanOrEqual(3);
  // A key on a line of its own puts about 24px here.
  expect(summary.y - (tag.y + tag.height)).toBeLessThanOrEqual(10);
});

test("focus on the Back that closes Settings follows it across 768px both ways, and nothing else takes it", async ({
  page,
}) => {
  await page.route("**/api/passkeys", (r) => r.fulfill({ json: [] }));
  await mockSettingsApis(page, { schema: SCHEMA, settings: SETTINGS });
  await page.setViewportSize({ width: 767, height: 900 });
  await page.goto("/settings");
  const phoneBack = page.getByTestId("settings-header").getByRole("button", { name: "Back", exact: true });
  const wideBack = page.getByRole("banner").getByRole("button", { name: "Back", exact: true });
  await phoneBack.focus();
  await page.setViewportSize({ width: 768, height: 900 });
  await expect(wideBack).toBeFocused();
  await page.setViewportSize({ width: 767, height: 900 });
  await expect(phoneBack).toBeFocused();
  // Focus on nothing stays there in both directions.
  await phoneBack.blur();
  await page.setViewportSize({ width: 768, height: 900 });
  await expect(wideBack).toBeVisible();
  await page.setViewportSize({ width: 767, height: 900 });
  await expect(phoneBack).toBeVisible();
  expect(await page.evaluate(() => document.activeElement === document.body)).toBe(true);
});

test("with a mouse a focused copy button shows whole where its line leaves under 30px, adding no line", async ({
  page,
}) => {
  await page.setViewportSize({ width: 1280, height: 960 });
  await open(page, "idle-and-sleep", "Stop Idle Structured view Sessions after");
  const r = row(page, "acp.auto_stop_idle_secs");
  const tag = await box(r.getByText("Structured view only"));
  expect((await box(r.getByText(IDLE_SUMMARY))).y - (tag.y + tag.height)).toBeLessThanOrEqual(10);
  const button = r.getByRole("button", { name: "Copy config key" });
  expect((await box(button.locator("xpath=../.."))).width).toBeLessThan(30);
  await button.focus();
  const b = await box(button);
  const over = await box(button.locator(".."));
  expect(b.x).toBeGreaterThanOrEqual(over.x - 0.5);
  expect(b.x + b.width).toBeLessThanOrEqual(over.x + over.width + 0.5);
  const hit = await page.evaluate(
    ([x, y]) => document.elementFromPoint(x, y)?.closest("button")?.getAttribute("aria-label"),
    [b.x + b.width / 2, b.y + b.height / 2],
  );
  expect(hit).toBe("Copy config key");
  // Its 4px focus ring (index.css) shows whole, within the gap before the control column.
  const ring = await button.evaluate((btn) => {
    const r = btn.getBoundingClientRect();
    const column = btn.closest(".col-start-1")!.getBoundingClientRect();
    let clippedBy = null;
    for (let e = btn.parentElement; e && !clippedBy; e = e.parentElement) {
      const q = e.getBoundingClientRect();
      if (getComputedStyle(e).overflowX !== "visible" && (r.left - 4 < q.left || r.right + 4 > q.right))
        clippedBy = e.className;
    }
    return { clippedBy, pastGap: r.right + 4 - (column.right + 16) };
  });
  expect(ring.clippedBy).toBeNull();
  expect(ring.pastGap).toBeLessThanOrEqual(0);
  // Left of the button, where the box reaches back over the line's end, a click still goes to what is under it.
  const underEdge = await button.evaluate((btn) => {
    const r = btn.parentElement!.getBoundingClientRect();
    return btn.parentElement!.contains(document.elementFromPoint(r.left + 1, r.top + r.height / 2));
  });
  expect(underEdge).toBe(false);
});

test("on a phone a switch takes taps 8px above and below its 26px track", async ({ page }) => {
  await page.setViewportSize({ width: 375, height: 812 });
  await open(page, "defaults", "Start in Yolo mode");
  const b = await box(row(page, "session.yolo_mode_default").getByRole("switch"));
  for (const y of [b.y - 8, b.y + b.height + 8]) {
    const hit = await page.evaluate(
      ([x, y]) => document.elementFromPoint(x, y)?.closest("[role=switch]") != null,
      [b.x + b.width / 2, y],
    );
    expect(hit, `tap at y=${y}`).toBe(true);
  }
});

test("on a phone stacked plugin switches each keep their own taps", async ({ page }) => {
  await page.setViewportSize({ width: 375, height: 812 });
  const plugin = (id: string) => ({
    ...{ id, name: id, version: "1.0.0", description: "", icon: null, icon_asset_url: null, enabled: true },
    ...{ builtin: false, validation: "community", source: `gh:acme/${id}`, capabilities: ["notifications"] },
    ...{ ui_contributions: [], granted: true, needs_reapproval: false },
  });
  await page.route("**/api/passkeys", (r) => r.fulfill({ json: [] }));
  await page.route(
    (url) => url.pathname === "/api/plugins",
    (r) => r.fulfill({ json: { plugins: [plugin("Desks"), plugin("Build")], load_errors: [] } }),
  );
  const field = { ...SCHEMA[0]!, field: "notify_muted_plugins", label: "Notifications from plugins" };
  await mockSettingsApis(page, { schema: [{ ...field, widget: { kind: "custom", id: "plugin-notifications" } }] });
  await page.goto("/settings/defaults");
  const [upper, lower] = [page.getByRole("switch", { name: "Desks" }), page.getByRole("switch", { name: "Build" })];
  const [a, b] = [await box(upper), await box(lower)];
  for (const [y, name] of [
    [a.y + a.height + 8, "Desks"],
    [b.y - 8, "Build"],
  ] as const) {
    const hit = await page.evaluate(
      ([x, y]) => document.elementFromPoint(x, y)?.closest("[role=switch]")?.getAttribute("aria-label"),
      [a.x + a.width / 2, y],
    );
    expect(hit, `tap at y=${y}`).toBe(name);
  }
});

// Every page with one open, one advanced and one terminal app row in each section, captured at three widths for review.
// At 1440px every card on a page ends at one right edge. Logs keeps its log viewer at the page's full width, MCP
// servers' list is still an untitled block, and Plugins (empty here), Skills, Speech and Suggestions draw their own
// surfaces, not cards; each is left to its own page issue.
const EDGE_EXEMPT = new Set<string>(["logs", "mcp-servers", "plugins", "skills", "speech", "suggestions"]);
// Hand-written pages and hand-written blocks: the headings the page shows with SWEEP's rows. Layout's "Panels" card
// needs rows SWEEP does not have. Defaults' "Profile" card has no schema row;
// "Agent" and "Structured view" are its two schema sections.
const HEADINGS: Record<string, string[]> = {
  defaults: ["Profile", "Agent", "Structured view"],
  layout: ["Sidebar", "Files pane", "Diff"],
  trash: ["Deleted Sessions"],
  "web-terminal": ["Text", "Phone keys", "Switching Sessions"],
};
const PAGES = SETTINGS_GROUPS.flatMap((g) => g.pages).filter((p) => !("unavailable" in p && p.unavailable));
const SWEEP = [...new Set(PAGES.flatMap((p) => ("sections" in p ? (p.sections as readonly string[]) : [])))]
  .flatMap((section) =>
    [
      { field: "open", label: `${section} open` },
      { field: "folded", label: `${section} folded`, advanced: true },
      { field: "tui", label: `${section} tui`, tui_only: true },
    ].map((d) => ({ ...SCHEMA[0]!, web_tab: undefined, summary: "What it does.", section, ...d })),
  )
  .concat([
    KEY_BAR,
    // Trash and Layout take their rows by field name and `web_tab`, not by section.
    {
      ...SCHEMA[0]!,
      summary: "What it does.",
      section: "session",
      field: TRASH_FIELDS[0],
      label: "trash open",
      web_tab: undefined,
    },
    {
      ...SCHEMA[0]!,
      summary: "What it does.",
      section: "web",
      field: "layout_open",
      label: "layout open",
      web_tab: "layout",
    },
  ] as never);

test.describe("every page", () => {
  for (const { id } of PAGES) {
    test(`${id} page: every card ends at one right edge`, async ({ page }, info) => {
      await page.route("**/api/passkeys", (r) => r.fulfill({ json: [] }));
      // The reads hand-written pages make, empty.
      await page.route("**/api/suggestions/mappings", (r) => r.fulfill({ json: { mappings: [] } }));
      await page.route("**/api/mcp/auth", (r) => r.fulfill({ json: { logins: [] } }));
      await page.route("**/api/mcp/servers", (r) =>
        r.fulfill({
          json: {
            agent: "claude",
            effective: [],
            keptOnRemoval: [],
            disabled: [],
            conflicts: [],
            driftPaused: false,
            nativeStore: "/h/.claude.json",
          },
        }),
      );
      await page.route("**/api/system/logs**", (r) =>
        r.fulfill({ json: { status: "available", content: "a log line", lineCount: 1, truncated: false } }),
      );
      await page.route(/\/api\/profiles\/[^/]+\/settings$/, (r) => r.fulfill({ json: {} }));
      await mockSettingsApis(page, { schema: SWEEP, settings: () => ({}), about: () => ({ platform: "linux" }) });
      // A provider keeps the Suggestions tab, so its page does not fall back to another.
      await page.route("**/api/suggestions", (r) =>
        r.fulfill({
          json: {
            providers: [{ id: "gh", name: "GitHub", status: "ok", enabled: true, sources: [] }],
            items: [],
            prefs: { homepage: false, sidebar: false, refresh_minutes: 15, show_source_ref: true, provider_order: [] },
          },
        }),
      );
      await page.goto(`/settings/${id}`);
      await expect(page.locator(`[data-settings-tab="${id}"]`)).toHaveAttribute("aria-current", "page");
      const edges = () =>
        page.getByTestId("settings-page").evaluate((root) =>
          // Cards are CARD surfaces not set inside another card.
          [...root.querySelectorAll<HTMLElement>(".rounded-xl.shadow-md")]
            .filter((c) => !c.parentElement?.closest(".rounded-xl.shadow-md") && c.offsetParent !== null)
            .map((c) => Math.round(c.getBoundingClientRect().right)),
        );
      const root = page.getByTestId("settings-page");
      const sections = (PAGES.find((p) => p.id === id) as { sections?: readonly string[] }).sections ?? [];
      // Every card the page must show: each section's fixture row, plus the headings of a hand-written page.
      for (const section of sections) {
        await expect(
          root.getByText(`${section} open`, { exact: true }),
          `${id}: fixture row of section "${section}"`,
        ).toBeVisible();
      }
      if (EDGE_EXEMPT.has(id)) await expect(root.locator("h3").first()).toBeVisible();
      else {
        for (const title of HEADINGS[id] ?? []) {
          const heading = root.getByRole("heading", { name: title, exact: true });
          await expect(heading, `${id}: card "${title}"`).toBeVisible();
          // A heading shares its <section> with the card of its rows.
          await expect(
            root
              .locator("section")
              .filter({ has: page.getByRole("heading", { name: title, exact: true }) })
              .locator(".rounded-xl.shadow-md")
              .first(),
            `${id}: card "${title}" has a card surface`,
          ).toBeVisible();
        }
        const expected = Math.max(1, sections.length, (HEADINGS[id] ?? []).length);
        await expect
          .poll(async () => (await edges()).length, `${id}: expected at least ${expected} cards`)
          .toBeGreaterThanOrEqual(expected);
      }
      if (id === "web-terminal") {
        await expect(root.locator("section")).toHaveCount(3);
        await expect.poll(async () => (await edges()).length).toBe(3);
        await expect(root.getByRole("radio", { name: /^Always/ })).toBeVisible();
        await expect(root.getByRole("radio", { name: /^Only with keyboard/ })).toBeVisible();
        await expect(root.getByRole("heading", { name: "Every browser" })).toHaveCount(0);
        await expect(root.getByRole("heading", { name: "This browser" })).toHaveCount(0);
        await expect(root.getByText("Web dashboard only", { exact: true })).toHaveCount(0);
      }

      for (const width of [1280, 390, 1440]) {
        await page.setViewportSize({ width, height: 960 });
        await info.attach(`${id}-${width}`, {
          body: await page.screenshot({ fullPage: true }),
          contentType: "image/png",
        });
      }
      if (EDGE_EXEMPT.has(id)) return;
      const rights = await edges();
      expect(new Set(rights).size, `card right edges ${rights.join(", ")}`).toBeLessThanOrEqual(1);
    });
  }
});

for (const target of ["words", "knob"] as const) {
  test(`clicking Keep forever's ${target} with a typed amount saves only the 0`, async ({ page }) => {
    await open(page, "idle-and-sleep", "Purge after");
    const saves: unknown[] = [];
    await page.route(
      (url) => url.pathname.endsWith("/settings"),
      (route) => {
        if (route.request().method() !== "PATCH") return route.fallback();
        saves.push(route.request().postDataJSON());
        return route.fulfill({ json: route.request().postDataJSON() });
      },
    );
    const r = row(page, "session.trash_retention_minutes");
    await r.getByRole("spinbutton").fill("5");
    // A 5 would be saved on the press, before the click's 0, so the first save decides.
    await (target === "words" ? r.getByText("Keep forever", { exact: true }) : r.getByRole("switch")).click();
    await expect.poll(() => saves.length).toBeGreaterThan(0);
    expect(saves).toEqual([{ session: { trash_retention_minutes: 0 } }]);
  });
}

test("0.5 days is valid to the browser and saves 720 minutes", async ({ page }) => {
  await open(page, "idle-and-sleep", "Purge after");
  const saves: unknown[] = [];
  await page.route(
    (url) => url.pathname.endsWith("/settings"),
    (route) => {
      if (route.request().method() !== "PATCH") return route.fallback();
      saves.push(route.request().postDataJSON());
      return route.fulfill({ json: route.request().postDataJSON() });
    },
  );
  const r = row(page, "session.trash_retention_minutes");
  await expect(r.getByLabel("Purge after unit")).toHaveValue("1440");
  const amount = r.getByRole("spinbutton");
  await amount.fill("0.5");
  expect(await amount.evaluate((el: HTMLInputElement) => el.validity.valid)).toBe(true);
  await amount.press("Enter");
  await expect.poll(() => saves).toEqual([{ session: { trash_retention_minutes: 720 } }]);
});

for (const [section, field, label, unit, max, value, pick, typed, saved, tab] of [
  ["session", "snooze_duration_minutes", "Snooze for", "minutes", 43200, 1, "1440", "1", 1440, "idle-and-sleep"],
  [
    "web",
    "notify_wait_for_response_secs",
    "Wait before notifying",
    "seconds",
    600,
    600,
    "3600",
    "0.1",
    360,
    "notifications",
  ],
] as const) {
  test(`${label} at ${value}, shown in a larger unit, stays valid to the browser and saves nothing`, async ({
    page,
  }) => {
    const min = section === "session" ? 1 : 0;
    const schema = [{ ...SCHEMA[2]!, section, field, label, widget: { kind: "number", min, max, unit }, web_tab: tab }];
    await page.route("**/api/passkeys", (r) => r.fulfill({ json: [] }));
    await mockSettingsApis(page, { schema, settings: () => ({ [section]: { [field]: value } }) });
    const saves: unknown[] = [];
    await page.route(
      (url) => url.pathname.endsWith("/settings"),
      (route) => {
        if (route.request().method() !== "PATCH") return route.fallback();
        saves.push(route.request().postDataJSON());
        return route.fulfill({ json: route.request().postDataJSON() });
      },
    );
    await page.goto(`/settings/${tab}`);
    const r = row(page, `${section}.${field}`);
    await r.getByLabel(`${label} unit`).selectOption(pick);
    const amount = r.getByRole("spinbutton");
    expect(await amount.evaluate((el: HTMLInputElement) => el.validity.valid)).toBe(true);
    await expect(amount).not.toHaveAttribute("aria-invalid");
    await amount.blur();
    // A later save in the larger unit shows the untouched amount sent nothing before it.
    await amount.fill(typed);
    await amount.press("Enter");
    await expect.poll(() => saves).toEqual([{ [section]: { [field]: saved } }]);
  });
}

for (const width of [375, 1280]) {
  test(`at ${width}px a unit picker, a zero switch and a plain number end at one edge, the box whole`, async ({
    page,
  }) => {
    await page.setViewportSize({ width, height: 900 });
    await open(page, "idle-and-sleep", "Purge after");
    await expect(row(page, "session.trash_retention_minutes").getByLabel("Purge after unit")).toHaveValue("1440");
    await expect(row(page, "session.auto_stop_idle_secs").getByRole("spinbutton")).toHaveCount(0);
    const edges = [];
    for (const key of ["trash_retention_minutes", "auto_stop_idle_secs", "session_id_poller_max_threads"]) {
      const r = row(page, `session.${key}`);
      const label = await box(r.locator(".col-start-1").first());
      const control = await box(r.locator(".grid > *", { has: page.locator("[role=switch], input") }).first());
      if (width < 640 && key !== "session_id_poller_max_threads")
        expect(control.y, key).toBeGreaterThanOrEqual(label.y + label.height - 1);
      else expect(control.y, key).toBeLessThan(label.y + label.height);
      const input = r.getByRole("spinbutton");
      if (await input.count()) {
        expect((await box(input)).width, key).toBeGreaterThanOrEqual(60);
        // Five digits fit: picking minutes on 30 days shows 43200.
        // A span, not a canvas: the shorthand font is empty once tabular-nums is set.
        const room = await input.evaluate((el: HTMLInputElement) => {
          const css = getComputedStyle(el);
          const probe = document.createElement("span");
          for (const k of ["fontFamily", "fontSize", "fontWeight", "fontVariantNumeric", "letterSpacing"] as const)
            probe.style[k] = css[k];
          probe.style.position = "absolute";
          probe.textContent = "43200";
          document.body.append(probe);
          const text = probe.getBoundingClientRect().width;
          probe.remove();
          return el.clientWidth - parseFloat(css.paddingLeft) - parseFloat(css.paddingRight) - text;
        });
        expect(room, key).toBeGreaterThanOrEqual(0);
      }
      // The unit picker fits its longest unit, with room on the right for the native arrow.
      const picker = r.locator("select");
      if (await picker.count()) {
        const fit = await picker.evaluate((el: HTMLSelectElement) => {
          const css = getComputedStyle(el);
          const ctx = document.createElement("canvas").getContext("2d")!;
          ctx.font = css.font;
          const words = Math.max(...Array.from(el.options, (o) => ctx.measureText(o.text).width));
          const [left, right] = [parseFloat(css.paddingLeft), parseFloat(css.paddingRight)];
          return { room: el.clientWidth - left - right - words, right };
        });
        expect(fit.room, key).toBeGreaterThanOrEqual(0);
        expect(fit.right, key).toBeGreaterThanOrEqual(24);
      }
      edges.push(Math.round(control.x + control.width));
    }
    expect(new Set(edges).size, edges.join(",")).toBe(1);
  });
}

test("Web terminal Key bar saves the existing values through Settings", async ({ page }) => {
  await page.route("**/api/passkeys", (r) => r.fulfill({ json: [] }));
  await mockSettingsApis(page, {
    schema: [KEY_BAR],
    settings: () => ({ web: { mobile_key_bar: "always" } }),
  });
  const saves: unknown[] = [];
  await page.route(
    (url) => url.pathname === "/api/settings",
    (route) => {
      if (route.request().method() !== "PATCH") return route.fallback();
      const body = route.request().postDataJSON();
      saves.push(body);
      return route.fulfill({ json: body });
    },
  );
  await page.goto("/settings/web-terminal");
  const keyBar = row(page, "web.mobile_key_bar");
  const always = keyBar.getByRole("radio", { name: /^Always/ });
  const keyboard = keyBar.getByRole("radio", { name: /^Only with keyboard/ });
  await expect(always).toBeChecked();
  await keyboard.click();
  await expect.poll(() => saves).toEqual([{ web: { mobile_key_bar: "keyboard" } }]);
  await expect(keyboard).toBeChecked();
  await always.click();
  await expect
    .poll(() => saves)
    .toEqual([{ web: { mobile_key_bar: "keyboard" } }, { web: { mobile_key_bar: "always" } }]);
  await expect(always).toBeChecked();
});
