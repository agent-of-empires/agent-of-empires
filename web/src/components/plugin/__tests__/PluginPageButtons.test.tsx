// @vitest-environment jsdom

import { cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import { MemoryRouter } from "react-router-dom";
import { afterEach, expect, it, vi } from "vitest";
import type { PluginPage } from "../../../lib/api";
import { PluginPageButtons, PluginPageDrawerRows, PluginPageSidebarRows } from "../PluginPageButtons";

const h = vi.hoisted(() => ({ pages: null as PluginPage[] | null, navigate: vi.fn() }));
vi.mock("../../../lib/pluginUiContext", () => ({ usePluginPages: () => h.pages }));
vi.mock("../../../lib/sessionRoute", () => ({ requestNavigate: (path: string) => h.navigate(path) }));

const page = (id: string, title: string, placement?: PluginPage["placement"]): PluginPage => ({
  plugin_id: "acme.kit",
  id,
  title,
  icon: "kanban",
  url: `/api/plugins/acme.kit/pages/${id}`,
  capabilities: [],
  placement,
});

afterEach(cleanup);

it("renders one button per page, marks the open one, and navigates on click", () => {
  h.pages = [page("board", "Board"), page("stats", "Stats")];
  render(
    <MemoryRouter initialEntries={["/plugins/acme.kit/board"]}>
      <PluginPageButtons sidebarVisible={false} />
    </MemoryRouter>,
  );
  expect(screen.getByRole("button", { name: "Board" }).getAttribute("aria-current")).toBe("page");
  expect(screen.getByRole("button", { name: "Stats" }).getAttribute("aria-current")).toBeNull();
  fireEvent.click(screen.getByRole("button", { name: "Stats" }));
  expect(h.navigate).toHaveBeenCalledExactlyOnceWith("/plugins/acme.kit/stats");
});

it("lists one drawer row per page, with its title, and navigates on tap", () => {
  h.navigate.mockClear();
  h.pages = [page("board", "Board"), page("stats", "Stats")];
  render(<PluginPageDrawerRows />);
  const rows = within(screen.getByRole("navigation", { name: "Plugin pages" })).getAllByRole("button");
  expect(rows.map((r) => r.textContent)).toEqual(["Board", "Stats"]);
  fireEvent.click(rows[0]);
  expect(h.navigate).toHaveBeenCalledExactlyOnceWith("/plugins/acme.kit/board");
});

it("keeps sidebar pages out of the header while the sidebar shows them, and lists every page in the drawer", () => {
  h.pages = [page("board", "Board", "header"), page("stats", "Stats", "sidebar"), page("old", "Old")];
  const headerNames = (sidebarVisible: boolean) => {
    const { unmount } = render(
      <MemoryRouter>
        <PluginPageButtons sidebarVisible={sidebarVisible} />
      </MemoryRouter>,
    );
    const names = screen.getAllByRole("button").map((b) => b.getAttribute("aria-label"));
    unmount();
    return names;
  };
  expect(headerNames(true)).toEqual(["Board", "Old"]);
  expect(headerNames(false)).toEqual(["Board", "Stats", "Old"]);

  render(<PluginPageDrawerRows />);
  expect(screen.getAllByRole("button").map((r) => r.textContent)).toEqual(["Board", "Stats", "Old"]);
});

it("lists only sidebar pages as sidebar rows, icon only on the compact rail, and navigates on click", () => {
  h.navigate.mockClear();
  h.pages = [page("board", "Board"), page("stats", "Stats", "sidebar")];
  const { rerender } = render(<PluginPageSidebarRows compact={false} rowClass="row" />);
  const row = screen.getByRole("button");
  expect(row.textContent).toBe("Stats");
  expect(row.getAttribute("aria-label")).toBeNull();
  fireEvent.click(row);
  expect(h.navigate).toHaveBeenCalledExactlyOnceWith("/plugins/acme.kit/stats");

  rerender(<PluginPageSidebarRows compact rowClass="row" />);
  expect(screen.getByRole("button", { name: "Stats" }).textContent).toBe("");
});
