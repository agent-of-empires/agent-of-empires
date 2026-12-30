// @vitest-environment jsdom

import { afterEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, screen, within } from "@testing-library/react";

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
    expect(within(dialog).getByText("An idle session restarts to apply a change.")).toBeTruthy();
    expect(String(fetchSpy.mock.calls[0]![0])).toBe("/api/mcp/toggles?session=s1");
  });
});
