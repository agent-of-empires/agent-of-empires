// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { SidebarViewMenu } from "../sidebar/SidebarViewMenu";

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
});

function setup(sidebarOpen = true) {
  const props = {
    sidebarOpen,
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
  };
  const view = render(<SidebarViewMenu {...props} />);
  const open = () => fireEvent.click(screen.getByTestId("sidebar-view-toggle"));
  const rerender = (next: Partial<typeof props>) => view.rerender(<SidebarViewMenu {...props} {...next} />);
  return { props, open, rerender };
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

  it("closes when the sidebar closes without checkVisibility", () => {
    const desc = Object.getOwnPropertyDescriptor(Element.prototype, "checkVisibility");
    Reflect.deleteProperty(Element.prototype, "checkVisibility");
    try {
      const { open, rerender } = setup(true);
      open();
      expect(screen.getByTestId("sidebar-view-menu")).toBeTruthy();
      rerender({ sidebarOpen: false });
      expect(screen.queryByTestId("sidebar-view-menu")).toBeNull();
      rerender({ sidebarOpen: true });
      expect(screen.queryByTestId("sidebar-view-menu")).toBeNull();
    } finally {
      if (desc) Object.defineProperty(Element.prototype, "checkVisibility", desc);
    }
  });

  it("bounds its height by visualViewport so a phone keyboard cannot cover it", () => {
    vi.stubGlobal("visualViewport", { offsetTop: 20, height: 280 });
    const { open } = setup(true);
    open();
    // anchor bottom is 0 in jsdom -> top = 4, bottom = 20 + 280 = 300, maxHeight = 300 - 4 - 8 = 288.
    expect(screen.getByTestId("sidebar-view-menu").style.maxHeight).toBe("288px");
  });
});
