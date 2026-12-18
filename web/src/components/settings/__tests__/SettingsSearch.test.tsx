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
];

afterEach(cleanup);

function search(query: string) {
  const onJump = vi.fn();
  render(<SettingsSearch schema={SCHEMA} sidebar={buildSidebar()} loading={false} onJump={onJump} />);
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
});
