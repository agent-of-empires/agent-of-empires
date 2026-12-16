import { describe, expect, it } from "vitest";
import { buildSettingsSearchIndex } from "../settingsSearchIndex";
import type { SettingsSearchRow } from "../settingsSearchRows";
import type { SidebarItem } from "../settingsSidebar";
import type { TabId } from "../settingsRoutes";
import { descriptor } from "./fixtures";

const tab = (id: TabId, label: string, extra: Partial<SidebarItem> = {}): SidebarItem =>
  ({ kind: "tab", id, label, ...extra }) as SidebarItem;
const divider = (label: string): SidebarItem => ({ kind: "divider", label });

const SIDEBAR: SidebarItem[] = [
  divider("Dashboard"),
  tab("theme", "Theme"),
  tab("notifications", "Notifications"),
  tab("layout", "Panels"),
  tab("web-terminal", "Terminal"),
  divider("Sessions"),
  tab("defaults", "Defaults"),
  divider("Environment"),
  tab("sandbox", "Sandbox"),
  tab("tmux", "Tmux"),
];

describe("buildSettingsSearchIndex", () => {
  const ROWS: SettingsSearchRow[] = [
    { id: "split", tab: "layout", label: "Split view", summary: "Two columns.", keywords: ["side by side"] },
    { id: "devices", tab: "devices", label: "Connected devices", summary: "Signed-in browsers." },
    { id: "hidden", tab: "layout", label: "Hidden here", summary: "Not rendered.", available: () => false },
  ];

  it("lists each sidebar page, and the rows and fields of pages it shows, located by its groups", () => {
    const index = buildSettingsSearchIndex(
      [descriptor({ section: "sandbox", field: "enabled_by_default", label: "Enabled by Default" })],
      [
        divider("Dashboard"),
        tab("layout", "Panels", { blurb: "Side panels.", keywords: ["dock"] }),
        ...SIDEBAR.slice(6),
      ],
      ROWS,
    );
    const by = (key: string) => index.find((h) => h.key === key);
    expect(by("page:layout")).toMatchObject({
      kind: "page",
      label: "Panels",
      location: "Dashboard",
      plain: "Side panels.",
      keywords: ["dock"],
    });
    expect(by("row:split")).toMatchObject({
      kind: "row",
      anchor: "split",
      tab: "layout",
      location: "Dashboard › Panels",
    });
    expect(by("sandbox.enabled_by_default")?.location).toBe("Environment › Sandbox");
    // Devices is not in this sidebar, and the other row says its page won't render it: neither has anywhere to jump.
    expect(by("row:devices")).toBeUndefined();
    expect(by("row:hidden")).toBeUndefined();
  });
});
