// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { SidebarViewMenu } from "../sidebar/SidebarViewMenu";

afterEach(cleanup);

function setup() {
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
});
