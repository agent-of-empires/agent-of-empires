// @vitest-environment jsdom
// Every schema page: each block is a titled section, nothing is a checkbox, and Advanced and Terminal app come once
// each, last.
import { describe, expect, it, vi } from "vitest";
import { render, screen } from "@testing-library/react";
import { SettingsView } from "../SettingsView";
import { SETTINGS_GROUPS } from "../settings/settingsRoutes";

const PAGES = SETTINGS_GROUPS.flatMap((g) => g.pages).filter((p) => "sections" in p && p.sections?.length);
const row = (section: string, field: string, extra = {}) => ({
  ...{ section, field, label: `${section} ${field}`, widget: { kind: "toggle" }, category: section, description: "" },
  ...{ web_write: { policy: "allow" }, profile_overridable: false, validation: { rule: "none" }, advanced: false },
  ...extra,
});
// One open, one advanced and two terminal app rows per section, so both folds show on every page.
const SCHEMA = PAGES.flatMap((p) =>
  ("sections" in p ? (p.sections ?? []) : []).flatMap((s) => [
    row(s, `${p.id}_open`, { web_tab: p.id }),
    row(s, `${p.id}_more`, { web_tab: p.id, advanced: true }),
    row(s, `${p.id}_tui1`, { web_tab: p.id, tui_only: true }),
    row(s, `${p.id}_tui2`, { web_tab: p.id, tui_only: true }),
  ]),
);

vi.mock("../../lib/api", async (real) => ({
  ...(await real<typeof import("../../lib/api")>()),
  fetchSpeech: vi.fn(() => Promise.resolve(null)),
  fetchSkills: vi.fn(() => Promise.resolve({ skills: [], roots: [] })),
  fetchProfiles: vi.fn(() => Promise.resolve([{ name: "main", is_default: true }])),
  fetchSettings: vi.fn(() => Promise.resolve({})),
  getSettingsSchema: vi.fn(() => Promise.resolve(SCHEMA)),
}));

describe("Settings sections", () => {
  it.each(PAGES.map((p) => p.id))("%s: every block is titled, and the folds come once each, last", async (tab) => {
    render(
      <SettingsView
        onClose={() => {}}
        tab={tab}
        onSelectTab={() => {}}
        onServerAboutRefresh={() => {}}
        daemonPlatform="linux"
      />,
    );
    await screen.findAllByText(new RegExp(`_open$`));
    const page = screen.getByTestId("settings-page");
    for (const block of page.querySelectorAll("[data-settings-section]"))
      expect(block.closest("section")?.querySelector("h3")?.textContent, block.outerHTML.slice(0, 80)).toBeTruthy();
    const titles = [...page.querySelectorAll("section > div > h3")].map((h) => h.textContent);
    const folds = titles.filter((t) => t === "Advanced" || t === "Terminal app");
    expect(folds).toEqual(["Advanced", "Terminal app"]);
    expect(titles.slice(-2)).toEqual(folds);
    const checkboxes = [...page.querySelectorAll("input[type=checkbox]")].filter(
      (input) => input.closest("label")?.textContent?.trim() !== "Hide external skills already managed",
    );
    expect(checkboxes).toHaveLength(0);
  });

  it("puts the Logs folds above its log output, which isn't a setting", async () => {
    render(<SettingsView onClose={() => {}} tab="logs" onSelectTab={() => {}} onServerAboutRefresh={() => {}} />);
    const output = await screen.findByRole("heading", { name: "Server log" });
    const fold = await screen.findByTestId("settings-fold-advanced");
    expect(fold.compareDocumentPosition(output) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
  });
});
