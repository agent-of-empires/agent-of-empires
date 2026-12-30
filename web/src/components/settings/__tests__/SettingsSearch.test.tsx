// @vitest-environment jsdom

import { afterEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { SettingsSearch } from "../SettingsSearch";
import { buildSidebar } from "../../SettingsView";
import type { SettingsFieldDescriptor } from "../../../lib/types";
import { descriptor } from "./fixtures";

const SCHEMA: SettingsFieldDescriptor[] = [
  descriptor({ section: "theme", field: "name", label: "Theme", category: "Theme" }),
  descriptor({
    section: "acp",
    field: "show_tool_durations",
    label: "Show tool-call durations",
    summary: "How long each tool call took",
    category: "Structured view",
  }),
  descriptor({ section: "plugin:acme.kit", field: "retries", label: "Retries" }),
];

afterEach(cleanup);

function search(query: string) {
  const onJump = vi.fn();
  render(
    <SettingsSearch
      schema={SCHEMA}
      sidebar={buildSidebar()}
      plugins={[{ id: "acme.kit", name: "Kit" }]}
      loading={false}
      onJump={onJump}
    />,
  );
  fireEvent.change(screen.getByPlaceholderText("Search settings..."), { target: { value: query } });
  return { onJump };
}

describe("SettingsSearch", () => {
  it("filters to matching settings and jumps with the resolved tab on select", () => {
    const { onJump } = search("tool-call");

    const hit = screen.getByTestId("settings-search-hit-acp-show_tool_durations");
    expect(hit.textContent).toContain("New Sessions › Defaults · How long each tool call took");
    expect(hit.textContent).toContain("acp.show_tool_durations");
    expect(screen.queryByTestId("settings-search-hit-theme-name")).toBeNull();

    fireEvent.click(hit);
    expect(onJump).toHaveBeenCalledWith(
      expect.objectContaining({
        kind: "setting",
        section: "acp",
        field: "show_tool_durations",
        tab: "defaults",
      }),
    );
  });

  it("a plugin's name finds its page first, then its settings, which name it", () => {
    const { onJump } = search("kit");

    const hits = screen.getAllByRole("option");
    expect(hits[0]!.textContent).toContain("KitPage");
    expect(hits[1]!.textContent).toContain("Agents & tools › Plugins › Kit");

    fireEvent.click(hits[0]!);
    expect(onJump).toHaveBeenCalledWith(expect.objectContaining({ kind: "page", tab: "plugins", plugin: "acme.kit" }));
  });

  it.each([
    ["Font size on a phone", "terminal-phone-font"],
    ["Font size on a computer", "terminal-computer-font"],
    ["Keys in the row", "mobile-keys"],
    ["Arrow joystick", "terminal-arrow-joystick"],
    ["Open the keyboard when you pick a Session", "terminal-auto-keyboard"],
    ["Keep terminals open", "terminal-keep-open"],
    ["Keep up to", "terminal-limit"],
    ["Scrollbar for full-screen apps", "terminal-scrollbar"],
  ])("finds terminal preferences by their labels: %s", (query, id) => {
    const { onJump } = search(query);
    const hit = screen.getAllByRole("option").find((option) => option.textContent?.includes(query));
    expect(hit).toBeDefined();
    fireEvent.click(hit!);
    expect(onJump).toHaveBeenCalledWith(expect.objectContaining({ kind: "row", tab: "web-terminal", anchor: id }));
  });
});
