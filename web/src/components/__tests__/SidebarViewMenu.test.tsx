// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, render, renderHook, screen, within } from "@testing-library/react";

import { createRef } from "react";
import { ContextMenu } from "../ContextMenu";
import { SidebarViewMenu } from "../sidebar/SidebarViewMenu";
import { useSidebarSelection } from "../sidebar/useSidebarSelection";
import { makeSession, makeWorkspace } from "./fixtures";
import { useKeyboardShortcuts, type ShortcutActions } from "../../hooks/useKeyboardShortcuts";

afterEach(cleanup);

function setup(overrides: Partial<Parameters<typeof SidebarViewMenu>[0]> = {}) {
  const props = {
    groupBy: "project" as const,
    onGroupByChange: vi.fn(),
    sort: "custom" as const,
    onSortChange: vi.fn(),
    pluginSorts: [{ pluginId: "p", entryId: "metric", label: "By metric" }] as never,
    pluginSortRef: null,
    onPluginSortChange: vi.fn(),
    filterOpen: false,
    onToggleFilter: vi.fn(),
    onNewGroup: vi.fn(),
    ...overrides,
  };
  render(<SidebarViewMenu {...props} />);
  const open = () => fireEvent.click(screen.getByTestId("sidebar-view-toggle"));
  return { props, open };
}

describe("SidebarViewMenu", () => {
  it("groups, sorts and shows the filter bar from one menu, closing on each choice", () => {
    const { props, open } = setup();
    open();
    expect(document.activeElement).toBe(screen.getByTestId("sidebar-view-group-project"));
    fireEvent.click(screen.getByTestId("sidebar-view-group-group"));
    expect(props.onGroupByChange).toHaveBeenCalledWith("group");
    expect(screen.queryByTestId("sidebar-view-menu")).toBeNull();

    open();
    fireEvent.click(screen.getByTestId("sidebar-view-sort-newest"));
    open();
    fireEvent.click(screen.getByTestId("sidebar-sort-option-plugin-metric"));
    open();
    fireEvent.click(screen.getByTestId("sidebar-filter-toggle"));
    expect([
      props.onSortChange.mock.calls,
      props.onPluginSortChange.mock.calls,
      props.onToggleFilter.mock.calls.length,
    ]).toEqual([[["newest"]], [[{ pluginId: "p", entryId: "metric" }]], 1]);
  });

  it("re-picking the current choice changes nothing", () => {
    const { props, open } = setup();
    open();
    fireEvent.click(screen.getByTestId("sidebar-view-group-project"));
    open();
    fireEvent.click(screen.getByTestId("sidebar-view-sort-custom"));
    expect([props.onGroupByChange.mock.calls.length, props.onSortChange.mock.calls.length]).toEqual([0, 0]);
  });

  it("names the view it shows in its name and tooltip, with only the icon inside", () => {
    const metric = { pluginId: "p", entryId: "metric" };
    for (const [overrides, name, sort] of [
      [{}, "List options: by repository, in custom order", "custom"],
      [{ groupBy: "group", sort: "name" }, "List options: grouped, sorted by name", "name"],
      [{ sort: "newest", filterOpen: true }, "List options: by repository, newest first", "newest"],
      [{ groupBy: "group", pluginSortRef: metric }, "List options: grouped, sorted by By metric", "plugin"],
      // A stale plugin ref falls back to the shared sort, as the menu's check does.
      [
        { sort: "name", pluginSortRef: { pluginId: "gone", entryId: "x" } },
        "List options: by repository, sorted by name",
        "name",
      ],
    ] as const) {
      setup(overrides);
      const trigger = screen.getByTestId("sidebar-view-toggle");
      fireEvent.focus(trigger);
      expect([
        trigger.getAttribute("aria-label"),
        screen.getByRole("tooltip").textContent,
        trigger.getAttribute("data-sort"),
        // No dot: a changed view is said in the name, not marked.
        [...trigger.children].map((c) => c.tagName.toLowerCase()),
      ]).toEqual([name, name, sort, ["svg"]]);
      cleanup();
    }
  });

  it("stays neutral while open, leaving amber to Needs you and the selection", () => {
    const { open } = setup();
    open();
    const classes = screen.getByTestId("sidebar-view-toggle").className.split(/\s+/);
    expect([classes.includes("text-brand-500"), classes.includes("bg-surface-700/60")]).toEqual([false, true]);
  });

  it("checks one choice per group, a plugin sort included, and names the filter item Show filter bar", () => {
    for (const overrides of [{}, { pluginSortRef: { pluginId: "p", entryId: "metric" }, filterOpen: true }]) {
      const { open } = setup(overrides);
      open();
      const menu = screen.getByRole("menu", { name: "List options" });
      const checked = (group: string) =>
        [...within(within(menu).getByRole("group", { name: group })).getAllByRole("menuitemradio")]
          .filter((i) => i.getAttribute("aria-checked") === "true")
          .map((i) => [i.textContent, i.querySelector("svg") !== null]);
      const filter = screen.getByTestId("sidebar-filter-toggle");
      expect([
        checked("Group by"),
        checked("Sort by"),
        filter.textContent,
        filter.getAttribute("aria-checked"),
      ]).toEqual(
        overrides.pluginSortRef
          ? [[["Repository", true]], [["By metric · this browser", true]], "Show filter bar", "true"]
          : [[["Repository", true]], [["Custom · drag to reorder", true]], "Show filter bar", "false"],
      );
      cleanup();
    }
  });

  it("keeps a locked view's choices focusable and described, picks nothing, and still drops a plugin sort", () => {
    const { props, open } = setup({
      lockReason: "Managed by CityHall.",
      pluginSortRef: { pluginId: "p", entryId: "metric" },
    });
    open();
    const reason = screen.getByTestId("sidebar-view-lock-reason");
    expect(reason.textContent).toBe("Managed by CityHall.");
    // Focus opens on the current grouping, which a disabled item would have skipped.
    expect(document.activeElement).toBe(screen.getByTestId("sidebar-view-group-project"));
    for (const id of ["sidebar-view-group-project", "sidebar-view-group-group", "sidebar-view-sort-name"]) {
      const item = screen.getByTestId(id) as HTMLButtonElement;
      expect([item.disabled, item.getAttribute("aria-disabled"), item.getAttribute("aria-describedby")]).toEqual([
        false,
        "true",
        reason.id,
      ]);
    }
    fireEvent.click(screen.getByTestId("sidebar-view-group-group"));
    fireEvent.click(screen.getByTestId("sidebar-view-sort-name"));
    expect([props.onGroupByChange.mock.calls.length, props.onSortChange.mock.calls.length]).toEqual([0, 0]);
    expect(screen.getByTestId("sidebar-view-menu")).toBeTruthy();
    expect(screen.getByTestId("sidebar-view-sort-custom").getAttribute("aria-disabled")).toBeNull();
    fireEvent.click(screen.getByTestId("sidebar-view-sort-custom"));
    expect(props.onSortChange).toHaveBeenCalledWith("custom");
  });

  it("hands focus to the trigger before a keyboard New group opens its dialog", () => {
    const trigger = () => screen.getByTestId("sidebar-view-toggle");
    const { props, open } = setup({ onNewGroup: vi.fn(() => expect(document.activeElement).toBe(trigger())) });
    open();
    // A keyboard click carries no pointer detail.
    fireEvent.click(screen.getByTestId("sidebar-view-new-group"), { detail: 0 });
    expect(props.onNewGroup).toHaveBeenCalledTimes(1);
  });

  it("moves with the arrow keys and hands focus back on Escape", () => {
    const { open } = setup();
    open();
    fireEvent.keyDown(document.activeElement!, { key: "ArrowDown" });
    expect(document.activeElement).toBe(screen.getByTestId("sidebar-view-group-group"));
    fireEvent.keyDown(document.activeElement!, { key: "Escape" });
    expect([screen.queryByTestId("sidebar-view-menu"), document.activeElement]).toEqual([
      null,
      screen.getByTestId("sidebar-view-toggle"),
    ]);
  });

  // #5345: the window listener that clears the sidebar selection on Escape ran after the view menu's dismissal.
  it("Escape that closes a popup keeps the sidebar selection; the next Escape clears it", () => {
    let closedMenu = () => false;
    // (popup, open it and return the element Escape is pressed on, whether it closed, whether the global Escape
    // shortcut sees the press that closes it)
    const cases: [string, () => HTMLElement, () => boolean, number][] = [
      [
        "View",
        () => {
          setup().open();
          return screen.getByTestId("sidebar-view-sort-name");
        },
        () => screen.queryByTestId("sidebar-view-menu") === null,
        // The List options menu keeps the Escape that closes it.
        0,
      ],
      // The row context menu already marks its Escape handled (ContextMenu.tsx).
      [
        "row context menu",
        () => {
          const onClose = vi.fn();
          const Menu = () => (
            <ContextMenu
              menu={{ x: 0, y: 0 }}
              menuRef={createRef<HTMLDivElement>()}
              testId="row-menu"
              onClose={onClose}
            >
              <button type="button">Rename</button>
            </ContextMenu>
          );
          render(<Menu />);
          closedMenu = () => onClose.mock.calls.length === 1;
          return screen.getByRole("button", { name: "Rename" });
        },
        () => closedMenu(),
        1,
      ],
    ];
    for (const [popup, open, closed, seen] of cases) {
      const rows = ["a", "b", "c"].map((id) => ({
        key: id,
        workspace: makeWorkspace(id, [makeSession({ id: `s-${id}` })]),
      }));
      const { result } = renderHook(() =>
        useSidebarSelection({
          rows,
          orderedIds: ["a", "b", "c"],
          triage: {} as Parameters<typeof useSidebarSelection>[0]["triage"],
          activeId: null,
          activeSessionId: null,
          onSelect: vi.fn(),
        }),
      );
      const ctrlClick = { metaKey: false, ctrlKey: true, shiftKey: false } as React.MouseEvent;
      act(() => result.current.handleRowActivate("a", ctrlClick, null));
      act(() => result.current.handleRowActivate("b", ctrlClick, null));
      const selected = () => ["a", "b", "c"].filter((id) => result.current.isSelected(id));
      expect(selected(), popup).toEqual(["a", "b"]);
      const onEscape = vi.fn();
      renderHook(() => useKeyboardShortcuts(() => ({ onEscape }) as unknown as ShortcutActions));

      fireEvent.keyDown(open(), { key: "Escape" });
      expect(closed(), popup).toBe(true);
      expect(selected(), popup).toEqual(["a", "b"]);
      expect(onEscape, popup).toHaveBeenCalledTimes(seen);

      fireEvent.keyDown(document.body, { key: "Escape" });
      expect(selected(), popup).toEqual([]);
      expect(onEscape, popup).toHaveBeenCalledTimes(seen + 1);
      cleanup();
    }
  });
});
