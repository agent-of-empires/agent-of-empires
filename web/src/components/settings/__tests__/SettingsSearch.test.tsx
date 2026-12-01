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
  // Listed before its exact key so a tie in fuzzy score would put it first.
  descriptor({ section: "acp", field: "default_agent_args", label: "Default agent arguments" }),
  descriptor({ section: "acp", field: "default_agent", label: "Default agent" }),
  descriptor({ section: "session", field: "yolo_mode_default", label: "Yolo mode" }),
];

afterEach(cleanup);

function search(query: string, sidebar = buildSidebar()) {
  const onJump = vi.fn();
  render(<SettingsSearch schema={SCHEMA} sidebar={sidebar} loading={false} onJump={onJump} />);
  const input = screen.getByPlaceholderText("Search settings...");
  fireEvent.change(input, { target: { value: query } });
  return { onJump, input };
}

describe("SettingsSearch", () => {
  it("filters to matching settings and jumps with the resolved tab on select", () => {
    const { onJump } = search("tool-call");

    const hit = screen.getByTestId("settings-search-hit-acp-show_tool_durations");
    expect(hit.textContent).toContain("Sessions › Structured view · How long each tool call took");
    expect(hit.textContent).toContain("acp.show_tool_durations");
    expect(screen.queryByTestId("settings-search-hit-theme-name")).toBeNull();

    fireEvent.click(hit);
    expect(onJump).toHaveBeenCalledWith(
      expect.objectContaining({
        kind: "setting",
        section: "acp",
        field: "show_tool_durations",
        tab: "structured-view",
      }),
    );
  });

  it("finds a page with no schema fields, and drops a page the sidebar hides", () => {
    const { onJump } = search("phone");
    const devices = screen.getByTestId("settings-search-hit-page-devices");
    expect(devices.textContent).toContain("Page");
    expect(devices.textContent).toContain("Dashboard · Browsers and phones signed in to the Web dashboard.");
    fireEvent.click(devices);
    expect(onJump).toHaveBeenCalledWith(expect.objectContaining({ kind: "page", tab: "devices" }));

    cleanup();
    search("logs");
    expect(screen.getByTestId("settings-search-hit-page-logs")).toBeTruthy();
    cleanup();
    search("logs", buildSidebar(true));
    expect(screen.queryByTestId("settings-search-hit-page-logs")).toBeNull();
  });

  it("finds a hand-written row and jumps to its anchor on its page", () => {
    const { onJump } = search("mobile key");
    const row = screen.getByTestId("settings-search-hit-row-mobile-keys");
    expect(row.textContent).toContain(
      "Dashboard › Terminal · Extra keys above a phone's keyboard in the live terminal.",
    );
    fireEvent.click(row);
    expect(onJump).toHaveBeenCalledWith(
      expect.objectContaining({ kind: "row", anchor: "mobile-keys", tab: "terminal" }),
    );
  });

  it("does not offer Passkeys where this browser can't add one, since the section hides there", () => {
    // jsdom has no PublicKeyCredential, as a browser without passkey support.
    search("passkey");
    expect(screen.queryByTestId("settings-search-hit-row-passkeys")).toBeNull();
    expect(screen.getByTestId("settings-search-hit-page-devices")).toBeTruthy();
  });

  it.each([
    ["dark mode", "page-theme"],
    ["phone", "page-devices"],
    ["yolo", "session-yolo_mode_default"],
    ["container", "page-sandbox"],
    ["remote", "page-security"],
    ["tunnel", "page-security"],
    ["mute", "page-notifications"],
  ])("%s finds %s", (query, hit) => {
    search(query);
    expect(screen.getByTestId(`settings-search-hit-${hit}`)).toBeTruthy();
  });

  it("offers no page or row on a scattered match, while a setting keeps cmdk's matching", () => {
    // "yolo" is scattered across "your" and "tools" on MCP servers, and transposed in "duratoins".
    search("yolo");
    expect(screen.getByTestId("settings-search-hit-session-yolo_mode_default")).toBeTruthy();
    expect(screen.queryByTestId("settings-search-hit-page-mcp")).toBeNull();
    cleanup();
    search("duratoins");
    expect(screen.getByTestId("settings-search-hit-acp-show_tool_durations")).toBeTruthy();
  });

  it("puts a pasted key first and selected, so Enter jumps to it", () => {
    const { onJump, input } = search("acp.default_agent");
    const first = document.querySelector("[cmdk-item]");
    expect(first?.getAttribute("data-testid")).toBe("settings-search-hit-acp-default_agent");
    expect(first?.getAttribute("data-selected")).toBe("true");
    fireEvent.keyDown(input, { key: "Enter" });
    expect(onJump).toHaveBeenCalledWith(
      expect.objectContaining({ section: "acp", field: "default_agent", tab: "structured-view" }),
    );
  });
});
