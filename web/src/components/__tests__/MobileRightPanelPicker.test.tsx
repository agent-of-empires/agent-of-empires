// @vitest-environment jsdom

import { describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen } from "@testing-library/react";

import { MobileRightPanelPicker } from "../MobileRightPanelPicker";
import { FileDiff } from "lucide-react";
import { makeSession } from "./fixtures";

const describePane = (id: string) => ({ title: id, icon: FileDiff });

function setup(overrides: Partial<Parameters<typeof MobileRightPanelPicker>[0]> = {}) {
  const onSelect = vi.fn();
  const onClose = vi.fn();
  const onPickShell = vi.fn();
  render(
    <MobileRightPanelPicker
      open
      active="agent"
      sessionTitle="s1"
      availablePanes={["diff"]}
      describePane={describePane}
      shellGroups={[]}
      onPickShell={onPickShell}
      shownShell={null}
      onSelect={onSelect}
      onClose={onClose}
      {...overrides}
    />,
  );
  return { onSelect, onClose, onPickShell };
}

describe("MobileRightPanelPicker", () => {
  it("lists every live paired shell and picks one", () => {
    const other = makeSession({ id: "s2", title: "Other", is_sandboxed: true });
    const shell = { sessionId: "s2", index: 1, mode: "container" as const, open: false };
    const { onPickShell } = setup({ shellGroups: [{ session: other, shells: [shell] }] });
    const row = screen.getByTestId("mobile-shell-pick-s2-1-container");
    expect(row.textContent).toContain("Other · 2");
    expect(row.textContent).toContain("Container");
    fireEvent.click(row);
    expect(onPickShell).toHaveBeenCalledWith(shell);
  });

  it("leaves out what the tab bar shows and lists only offered panes", () => {
    setup({ availablePanes: [], active: "paired" });
    for (const id of ["agent", "paired", "diff", "files", "agents"]) {
      expect(screen.queryByTestId(`mobile-right-panel-pick-${id}`)).toBeNull();
    }
    cleanup();
    const { onSelect } = setup({ availablePanes: ["diff", "files", "agents"], active: "agents" });
    expect([
      screen.queryByTestId("mobile-right-panel-pick-diff"),
      screen.queryByTestId("mobile-right-panel-pick-files"),
    ]).toEqual([null, null]);
    const background = screen.getByTestId("mobile-right-panel-pick-agents");
    expect(background.getAttribute("aria-current")).toBe("true");
    fireEvent.click(background);
    expect(onSelect).toHaveBeenCalledWith("agents");
  });

  it("closes on backdrop click and on Escape only", () => {
    const { onClose } = setup();
    fireEvent.keyDown(window, { key: "Enter" });
    expect(onClose).not.toHaveBeenCalled();
    fireEvent.keyDown(window, { key: "Escape" });
    expect(onClose).toHaveBeenCalledTimes(1);
    fireEvent.click(screen.getByTestId("mobile-right-panel-picker-backdrop"));
    expect(onClose).toHaveBeenCalledTimes(2);
  });
});
