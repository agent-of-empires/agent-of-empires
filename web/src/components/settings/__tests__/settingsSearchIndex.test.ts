import { describe, expect, it } from "vitest";
import { buildSettingsSearchIndex, type SettingsSearchHit } from "../settingsSearchIndex";
import type { SettingsSearchRow } from "../settingsSearchRows";
import type { SidebarItem } from "../settingsSidebar";
import type { TabId } from "../settingsTabs";
import { descriptor } from "./fixtures";

const tab = (id: TabId, label: string, extra: Partial<SidebarItem> = {}): SidebarItem =>
  ({ kind: "tab", id, label, ...extra }) as SidebarItem;
const divider = (label: string): SidebarItem => ({ kind: "divider", label });

const SIDEBAR: SidebarItem[] = [
  divider("Dashboard"),
  tab("theme", "Theme"),
  tab("notifications", "Notifications"),
  tab("panels", "Panels"),
  tab("terminal", "Terminal"),
  divider("Sessions"),
  tab("session", "Session"),
  tab("structured-view", "Structured view"),
  divider("Environment"),
  tab("sandbox", "Sandbox"),
  tab("tmux", "Tmux"),
];
const settings = (hits: SettingsSearchHit[]) =>
  hits.filter((h): h is Extract<SettingsSearchHit, { kind: "setting" }> => h.kind === "setting");

describe("buildSettingsSearchIndex", () => {
  it("includes schema-backed writable fields and resolves the jump tab", () => {
    const index = settings(
      buildSettingsSearchIndex(
        [
          descriptor({ section: "sandbox", field: "enabled_by_default", label: "Enabled by Default" }),
          descriptor({ section: "acp", field: "show_tool_durations", label: "Show tool-call durations" }),
          descriptor({ section: "web", field: "notify_on_idle", label: "Notify on idle" }),
          descriptor({ section: "web", field: "auto_open_diff_pane", label: "Open the diff panel", web_tab: "panels" }),
          descriptor({ section: "web", field: "mobile_key_bar", label: "Key bar", web_tab: "terminal" }),
        ],
        SIDEBAR,
      ),
    );

    expect(index.map((h) => `${h.section}.${h.field}`)).toEqual([
      "sandbox.enabled_by_default",
      "acp.show_tool_durations",
      "web.notify_on_idle",
      "web.auto_open_diff_pane",
      "web.mobile_key_bar",
    ]);
    expect(index.find((h) => h.field === "auto_open_diff_pane")?.tab).toBe("panels");
    expect(index.find((h) => h.field === "mobile_key_bar")?.tab).toBe("terminal");
    expect(index.find((h) => h.section === "acp")?.tab).toBe("structured-view");
    expect(index.find((h) => h.field === "notify_on_idle")?.tab).toBe("notifications");
    expect(index.find((h) => h.section === "sandbox")?.tab).toBe("sandbox");
  });

  it("omits diff, skills and telemetry fields: their pages render no schema control to focus", () => {
    const index = settings(
      buildSettingsSearchIndex(
        [
          descriptor({ section: "diff", field: "context_lines", label: "Context lines" }),
          descriptor({ section: "skills", field: "auto_propagate", label: "Auto propagate" }),
          descriptor({ section: "telemetry", field: "enabled", label: "Telemetry" }),
        ],
        [tab("diff", "Diff"), tab("skills", "Skills"), tab("telemetry", "Telemetry")],
      ),
    );
    expect(index).toEqual([]);
  });

  it("indexes plugin:<id> sections on the plugins tab", () => {
    const index = settings(
      buildSettingsSearchIndex(
        [descriptor({ section: "plugin:demo", field: "api_url", label: "API URL" })],
        [...SIDEBAR, tab("plugins", "Plugins")],
      ),
    );
    expect(index.map((h) => `${h.section}:${h.tab}`)).toEqual(["plugin:demo:plugins"]);
  });

  it("honors a known web_tab and falls back to the section tab for an unknown one", () => {
    const index = settings(
      buildSettingsSearchIndex(
        [
          descriptor({ section: "web", field: "a", label: "A", web_tab: "panels" }),
          descriptor({ section: "web", field: "b", label: "B", web_tab: "not-a-tab" }),
          descriptor({ section: "web", field: "c", label: "C" }),
          descriptor({ section: "serve", field: "d", label: "D" }),
        ],
        [...SIDEBAR, tab("updates", "Updates")],
      ),
    );
    expect(index.map((h) => h.tab)).toEqual(["panels", "notifications", "notifications", "updates"]);
  });

  it("skips local_only fields and fields on a page the sidebar lacks, so every hit can jump", () => {
    const schema = [
      descriptor({
        section: "sandbox",
        field: "node_path",
        label: "Node path",
        web_write: { policy: "local_only", reason: "host binary" },
      }),
      descriptor({ section: "diff", field: "context_lines", label: "Context lines" }),
      descriptor({ section: "made_up", field: "x", label: "X" }),
      descriptor({ section: "tmux", field: "prefix", label: "Prefix" }),
      descriptor({ section: "systemd", field: "enabled", label: "Systemd" }),
    ];
    const index = settings(buildSettingsSearchIndex(schema, SIDEBAR));
    expect(index.map((h) => h.section)).toEqual(["tmux"]);
  });

  it("packs label, the shown summary, section, and field into the searchable text, not the description", () => {
    const [hit] = settings(
      buildSettingsSearchIndex(
        [
          descriptor({
            section: "session",
            field: "max_concurrent_workers",
            label: "Max Concurrent Workers",
            summary: "How many agents run at once",
            description: "Developer detail only",
          }),
        ],
        SIDEBAR,
      ),
    );
    expect(hit.searchText).toBe("Max Concurrent Workers How many agents run at once session max_concurrent_workers");
    expect(hit.searchText).not.toContain("Developer detail");
  });

  const ROWS: SettingsSearchRow[] = [
    { id: "split", tab: "panels", label: "Split view", summary: "Two columns.", keywords: ["side by side"] },
    { id: "devices", tab: "devices", label: "Connected devices", summary: "Signed-in browsers." },
    { id: "hidden", tab: "panels", label: "Hidden here", summary: "Not rendered.", available: () => false },
  ];

  it("lists each sidebar page, and the rows and fields of pages it shows, located by its groups", () => {
    const index = buildSettingsSearchIndex(
      [descriptor({ section: "sandbox", field: "enabled_by_default", label: "Enabled by Default" })],
      [
        divider("Dashboard"),
        tab("panels", "Panels", { blurb: "Side panels.", keywords: ["dock"] }),
        ...SIDEBAR.slice(6),
      ],
      ROWS,
    );
    const by = (key: string) => index.find((h) => h.key === key);
    expect(by("page:panels")).toMatchObject({
      kind: "page",
      label: "Panels",
      location: "Dashboard",
      plain: "Side panels.",
      keywords: ["dock"],
    });
    expect(by("row:split")).toMatchObject({
      kind: "row",
      anchor: "split",
      tab: "panels",
      location: "Dashboard › Panels",
    });
    expect(by("sandbox.enabled_by_default")?.location).toBe("Environment › Sandbox");
    // Devices is not in this sidebar, and the other row says its page won't render it: neither has anywhere to jump.
    expect(by("row:devices")).toBeUndefined();
    expect(by("row:hidden")).toBeUndefined();
  });

  it("takes every location from the sidebar it is given, so renaming or regrouping a page moves its hits", () => {
    const schema = [descriptor({ section: "sandbox", field: "enabled_by_default", label: "Enabled by Default" })];
    const locations = (sidebar: SidebarItem[]) =>
      buildSettingsSearchIndex(schema, sidebar, ROWS)
        .filter((h) => h.kind !== "page")
        .map((h) => `${h.key}: ${h.location}`);
    expect(
      locations([divider("New Sessions"), tab("sandbox", "Isolation"), divider("Look"), tab("panels", "Panes")]),
    ).toEqual(["row:split: Look › Panes", "sandbox.enabled_by_default: New Sessions › Isolation"]);
    // A group named as its only page, and a sidebar with no dividers (CityHall's), show the page alone.
    expect(locations([divider("Sandbox"), tab("sandbox", "Sandbox"), tab("panels", "Panels")])).toEqual([
      "row:split: Sandbox › Panels",
      "sandbox.enabled_by_default: Sandbox",
    ]);
    expect(locations([tab("sandbox", "Sandbox")])).toEqual(["sandbox.enabled_by_default: Sandbox"]);
  });
});
