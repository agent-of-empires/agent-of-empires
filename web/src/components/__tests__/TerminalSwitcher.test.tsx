// @vitest-environment jsdom

import { describe, expect, it, vi } from "vitest";
import { fireEvent, render, screen } from "@testing-library/react";

import { TerminalSwitcherButton } from "../TerminalSwitcher";
import type { PairedShellGroup } from "../../lib/pairedShells";
import { makeSession } from "./fixtures";

const groups: PairedShellGroup[] = [
  {
    session: makeSession({ id: "a", title: "Alpha" }),
    shells: [{ sessionId: "a", index: 0, mode: "host", open: true }],
  },
  {
    session: makeSession({ id: "b", title: "Beta", is_sandboxed: true }),
    shells: [
      { sessionId: "b", index: 0, mode: "host", open: false },
      { sessionId: "b", index: 0, mode: "container", open: false },
    ],
  },
];

describe("TerminalSwitcher", () => {
  it("lists shells by Session and picks one, closing the menu", () => {
    const onPick = vi.fn();
    render(<TerminalSwitcherButton groups={groups} newTerminalFor="Alpha" onPick={onPick} onNew={vi.fn()} />);
    fireEvent.click(screen.getByRole("button", { name: "Switch terminal" }));
    const menu = screen.getByRole("menu", { name: "Paired terminals" });
    expect(screen.getByRole("group", { name: "Alpha" }).textContent).toContain("open");
    expect(screen.getByTestId("terminal-switcher-item-b-0-container").textContent).toContain("Container");
    // Unsandboxed shells show no mode.
    expect(screen.getByTestId("terminal-switcher-item-a-0-host").textContent).not.toContain("Host");
    expect(menu.textContent).toContain("New terminal for Alpha");
    fireEvent.click(screen.getByTestId("terminal-switcher-item-b-0-container"));
    expect(onPick).toHaveBeenCalledWith(groups[1]!.shells[1]);
    expect(screen.queryByRole("menu")).toBeNull();
  });
});
