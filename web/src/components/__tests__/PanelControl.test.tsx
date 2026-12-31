// @vitest-environment jsdom
import { describe, expect, it, vi } from "vitest";
import { act, fireEvent, render, screen } from "@testing-library/react";

import { PanelControl } from "../PanelControl";
import { closeOtherContextMenus } from "../../lib/menuBus";
import { BUILTIN_PANES } from "../../lib/panes";

const descriptorFor = (id: string) => {
  const d = BUILTIN_PANES.find((p) => p.id === id)!;
  return { title: d.title, icon: d.icon };
};

const setup = (open: boolean) => {
  const onTogglePane = vi.fn();
  render(
    <PanelControl
      open={open}
      onToggle={() => {}}
      badge={3}
      paneIds={["diff", "files"]}
      descriptorFor={descriptorFor}
      openIds={["diff"]}
      onTogglePane={onTogglePane}
    />,
  );
  return { onTogglePane };
};

describe("PanelControl", () => {
  it("lists panes checked while open, moves with the arrow keys, toggles the picked one, and hands focus back on Escape", () => {
    const { onTogglePane } = setup(true);
    const chevron = screen.getByRole("button", { name: "Panes" });
    fireEvent.click(chevron);
    const items = screen.getAllByRole("menuitemcheckbox");
    expect(items.map((i) => [i.textContent, i.getAttribute("aria-checked")])).toEqual([
      ["Diff", "true"],
      ["Files", "false"],
    ]);
    expect(document.activeElement).toBe(items[0]);
    fireEvent.keyDown(items[0]!, { key: "ArrowDown" });
    expect(document.activeElement).toBe(items[1]);
    fireEvent.keyDown(items[1]!, { key: "ArrowDown" });
    expect(document.activeElement).toBe(items[0]);
    fireEvent.keyDown(items[0]!, { key: "End" });
    expect(document.activeElement).toBe(items[1]);
    fireEvent.click(screen.getByTestId("pane-toggle-files"));
    expect([onTogglePane.mock.calls, screen.queryByRole("menu")]).toEqual([[["files"]], null]);

    fireEvent.click(chevron);
    fireEvent.keyDown(document.activeElement!, { key: "Escape" });
    expect([screen.queryByRole("menu"), document.activeElement]).toEqual([null, chevron]);
  });

  it("closes for a context menu that opens, and leaves the focus to it", () => {
    setup(true);
    const chevron = screen.getByRole("button", { name: "Panes" });
    fireEvent.click(chevron);
    expect(screen.queryByRole("menu")).not.toBeNull();
    act(() => closeOtherContextMenus());
    expect(screen.queryByRole("menu")).toBeNull();
    expect(document.activeElement).not.toBe(chevron);
  });
});
