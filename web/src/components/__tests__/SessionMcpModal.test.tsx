// @vitest-environment jsdom

import { afterEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, screen, waitFor, within } from "@testing-library/react";

import type { SessionResponse } from "../../lib/types";
import { jsonResponse, makeSession, makeWorkspace, openRowMenu } from "./fixtures";

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
});

function openFor(sessions: Partial<SessionResponse>[]) {
  const fetchSpy = vi.fn<typeof fetch>(async () =>
    jsonResponse({
      rows: [
        {
          key: "docs",
          plugin_id: null,
          enabled: false,
          decided_by: "global",
          shadowed_by: null,
          unknown: false,
          plugin_status: null,
        },
      ],
      plugins: [],
    }),
  );
  vi.stubGlobal("fetch", fetchSpy);
  openRowMenu(
    makeWorkspace(
      "w",
      sessions.map((s) => makeSession({ view: "structured", ...s })),
    ),
  );
  return fetchSpy;
}

describe("Session MCP servers", () => {
  it("opens the Session layer's toggles and flags a running agent", async () => {
    const fetchSpy = openFor([{ id: "s1", status: "Running" }]);
    fireEvent.click(screen.getByTestId("sidebar-context-menu-mcp-servers"));

    const dialog = await screen.findByRole("dialog", { name: "MCP servers" });
    expect((await within(dialog).findByTestId("mcp-toggle-docs")).textContent).toContain("Off, from global");
    expect(within(dialog).getByText("Applies at next agent start.")).toBeTruthy();
    expect(String(fetchSpy.mock.calls[0]![0])).toBe("/api/mcp/toggles?session=s1");
  });

  it("is not offered for a terminal Session", () => {
    openFor([{ id: "s1", status: "Idle", view: "terminal" }]);
    expect(screen.queryByTestId("sidebar-context-menu-mcp-servers")).toBeNull();
  });

  it("leaves the hint out for a stopped Session", async () => {
    openFor([{ id: "s1", status: "Stopped" }]);
    fireEvent.click(screen.getByTestId("sidebar-context-menu-mcp-servers"));

    const dialog = await screen.findByRole("dialog", { name: "MCP servers" });
    await within(dialog).findByTestId("mcp-toggle-docs");
    expect(within(dialog).queryByText("Applies at next agent start.")).toBeNull();
  });

  it("moves focus into the dialog and hands it back to the opener on close", async () => {
    openFor([{ id: "s1", status: "Running" }]);
    const opener = screen.getByTestId("sidebar-context-menu-mcp-servers");
    opener.focus();
    fireEvent.click(opener);

    const dialog = await screen.findByRole("dialog", { name: "MCP servers" });
    const panel = within(dialog).getByTestId("session-mcp-modal");
    await waitFor(() => expect(panel.contains(document.activeElement)).toBe(true));

    fireEvent.click(within(dialog).getByRole("button", { name: "Close" }));
    await waitFor(() => expect(screen.queryByRole("dialog", { name: "MCP servers" })).toBeNull());
    expect(document.activeElement).toBe(screen.getByTestId("sidebar-session-row"));
  });
});
