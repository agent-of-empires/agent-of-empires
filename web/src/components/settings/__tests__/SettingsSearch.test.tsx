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

  it("finds a page with no schema fields, and drops a page the sidebar hides", () => {
    const { onJump } = search("phone");
    const devices = screen.getByTestId("settings-search-hit-page-devices");
    expect(devices.textContent).toContain("Page");
    expect(devices.textContent).toContain("Access · Browsers and phones signed in to the Web dashboard.");
    fireEvent.click(devices);
    expect(onJump).toHaveBeenCalledWith(expect.objectContaining({ kind: "page", tab: "devices" }));

    cleanup();
    search("suggestions", buildSidebar(true));
    expect(screen.getByTestId("settings-search-hit-page-suggestions")).toBeTruthy();
    cleanup();
    search("suggestions");
    expect(screen.queryByTestId("settings-search-hit-page-suggestions")).toBeNull();
  });

  it("finds a hand-written row and jumps to its anchor on its page", () => {
    const { onJump } = search("mobile key");
    const row = screen.getByTestId("settings-search-hit-row-mobile-keys");
    expect(row.textContent).toContain(
      "Terminal › Web terminal · Extra keys above a phone's keyboard in the live terminal.",
    );
    fireEvent.click(row);
    expect(onJump).toHaveBeenCalledWith(
      expect.objectContaining({ kind: "row", anchor: "mobile-keys", tab: "web-terminal" }),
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
    expect(screen.queryByTestId("settings-search-hit-page-mcp-servers")).toBeNull();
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
      expect.objectContaining({ section: "acp", field: "default_agent", tab: "defaults" }),
    );
  });

  it("mounts the status region empty before a query, so the first count is announced", () => {
    const { input } = search("");
    const status = screen.getByRole("status");
    expect(status.textContent).toBe("");
    fireEvent.change(input, { target: { value: "show_tool_durations" } });
    expect(screen.getByRole("status")).toBe(status);
    expect(status.textContent).toBe("1 result");
  });

  it("counts what matches in the one status region, and says what matched nothing", () => {
    // What a screen reader hears from an element: its text without the aria-hidden parts.
    const spoken = (el: Element) => {
      const copy = el.cloneNode(true) as Element;
      copy.querySelectorAll("[aria-hidden]").forEach((node) => node.remove());
      return copy.textContent;
    };
    // (query, the field shows, the status region says)
    for (const [query, shown, said] of [
      ["show_tool_durations", "1 result", "1 result"],
      ["kubernetes", "0 results", "No settings match \u201ckubernetes\u201d"],
    ]) {
      const { input } = search(query);
      const statuses = screen.getAllByRole("status");
      expect(statuses, query).toHaveLength(1);
      expect(statuses[0].textContent, query).toContain(shown);
      expect(spoken(statuses[0]), query).toBe(said);
      expect(input.getAttribute("aria-describedby"), query).toBe(statuses[0].id);
      cleanup();
    }
    // Several matches count every hit the list shows.
    search("default agent");
    const hits = document.querySelectorAll("[cmdk-item]").length;
    expect(hits).toBeGreaterThan(1);
    expect(screen.getByRole("status").textContent).toBe(`${hits} results`);
  });

  it("shows the empty state for no match, and both clears empty the field and focus it", () => {
    const { input } = search("kubernetes");
    const empty = screen.getByTestId("settings-search-empty");
    expect(empty.textContent).toContain("No settings match \u201ckubernetes\u201d");
    expect(empty.textContent).toContain("sandbox.default_image");
    expect(empty.querySelector("[role]")).toBeNull();

    // The field's icon button, then the empty state's.
    for (const which of [0, 1]) {
      fireEvent.change(input, { target: { value: "kubernetes" } });
      input.blur();
      fireEvent.click(screen.getAllByRole("button", { name: "Clear search" })[which]);
      expect((input as HTMLInputElement).value, `button ${which}`).toBe("");
      expect(document.activeElement, `button ${which}`).toBe(input);
      expect(screen.getByRole("status").textContent, `button ${which}`).toBe("");
      expect(screen.queryByRole("button", { name: "Clear search" }), `button ${which}`).toBeNull();
      expect(input.getAttribute("aria-describedby"), `button ${which}`).toBeNull();
    }
  });

  it("leaves Enter on either clear to the button, not the highlighted hit", () => {
    // (query, which Clear search): the field's icon with a hit highlighted, then the empty state's.
    for (const [query, which] of [
      ["tool-call", 0],
      ["kubernetes", 1],
    ] as const) {
      const { onJump } = search(query);
      const button = screen.getAllByRole("button", { name: "Clear search" })[which];
      button.focus();
      // A prevented keydown stops the browser activating the focused button.
      expect(fireEvent.keyDown(button, { key: "Enter" }), query).toBe(true);
      expect(onJump, query).not.toHaveBeenCalled();
      cleanup();
    }
  });
});
