// @vitest-environment jsdom

import { fireEvent, renderHook, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import type { PluginCommand, PluginUiEntry } from "../../lib/api";

const { fetchMock, invokeMock } = vi.hoisted(() => ({
  fetchMock: vi.fn(),
  invokeMock: vi.fn(),
}));
vi.mock("../../lib/api", async (orig) => ({
  ...(await orig<typeof import("../../lib/api")>()),
  fetchPluginCommands: fetchMock,
  invokePluginCommand: invokeMock,
}));

import { usePluginCommands } from "../usePluginCommands";

const openPr: PluginCommand = {
  fqid: "plugin.acme.gh.open_pr",
  plugin_id: "acme.gh",
  id: "open_pr",
  title: "Open PR",
  description: "",
  keybinds: ["Ctrl+G"],
  action: { kind: "open-ui-link", slot: "detail-badge", id: "pr" },
};
const refresh: PluginCommand = {
  fqid: "plugin.acme.gh.refresh",
  plugin_id: "acme.gh",
  id: "refresh",
  title: "Refresh",
  description: "",
  keybinds: ["Ctrl+R"],
  action: null,
};

function badge(payload: Record<string, unknown>): PluginUiEntry {
  return { plugin_id: "acme.gh", slot: "detail-badge", id: "pr", session_id: "s1", payload };
}

const ctrl = (key: string) => ({ ctrlKey: true, shiftKey: false, altKey: false, metaKey: false, key });

beforeEach(() => {
  fetchMock.mockReset();
  invokeMock.mockReset();
  invokeMock.mockResolvedValue(true);
});
afterEach(() => vi.restoreAllMocks());

describe("usePluginCommands keybinds", () => {
  it("opens the single resolved link on the open-ui-link chord", async () => {
    const open = vi.spyOn(window, "open").mockReturnValue(null);
    fetchMock.mockResolvedValue({ commands: [openPr] });
    const { result, rerender } = renderHook(({ entries, sessionId }) => usePluginCommands(entries, sessionId), {
      initialProps: { entries: [badge({ href: "https://example.com/pr/1" })], sessionId: "s1" },
    });
    await waitFor(() => expect(result.current.actions.length).toBe(1));

    fireEvent.keyDown(document, ctrl("g"));
    expect(open).toHaveBeenCalledWith("https://example.com/pr/1", "_blank", "noopener,noreferrer");
    expect(result.current.overlay).toBeNull();

    // No palette is open: its always-mounted keybind consumer must still follow new links and Sessions.
    rerender({ entries: [badge({ href: "https://example.com/pr/2" })], sessionId: "s1" });
    fireEvent.keyDown(document, ctrl("g"));
    expect(open).toHaveBeenLastCalledWith("https://example.com/pr/2", "_blank", "noopener,noreferrer");
    rerender({ entries: [badge({ href: "https://example.com/pr/2" })], sessionId: "s2" });
    open.mockClear();
    fireEvent.keyDown(document, ctrl("g"));
    expect(open).not.toHaveBeenCalled();
  });

  it("invokes the worker on an action-less chord", async () => {
    fetchMock.mockResolvedValue({ commands: [refresh] });
    const { result } = renderHook(() => usePluginCommands([], "s1"));
    await waitFor(() => expect(result.current.actions.length).toBe(1));

    fireEvent.keyDown(document, ctrl("r"));
    expect(invokeMock).toHaveBeenCalledWith("plugin.acme.gh.refresh", "s1");
  });
});
