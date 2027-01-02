// @vitest-environment jsdom

import { cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import { MemoryRouter } from "react-router-dom";
import { afterEach, expect, it, vi } from "vitest";
import type { PluginPage, PluginUiEntry } from "../../../lib/api";
import { PluginPageDrawerRows, PluginPageSidebarRows } from "../PluginPageButtons";
import { TopBarPluginStrip } from "../TopBarPluginStrip";

const h = vi.hoisted(() => ({
  pages: null as PluginPage[] | null,
  entries: [] as PluginUiEntry[],
  navigate: vi.fn(),
}));
vi.mock("../../../lib/pluginUiContext", () => ({ usePluginPages: () => h.pages, usePluginUiEntries: () => h.entries }));
vi.mock("../../../lib/sessionRoute", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../../../lib/sessionRoute")>()),
  requestNavigate: (path: string) => h.navigate(path),
}));

const page = (id: string, title: string, placement?: PluginPage["placement"]): PluginPage => ({
  plugin_id: "acme.kit",
  id,
  title,
  icon: "kanban",
  url: `/api/plugins/acme.kit/pages/${id}`,
  capabilities: [],
  placement,
});

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
  h.entries = [];
});

it("renders one button per page, marks the open one, and navigates on click", () => {
  h.pages = [page("board", "Board"), page("stats", "Stats")];
  render(
    <MemoryRouter initialEntries={["/plugins/acme.kit/board"]}>
      <TopBarPluginStrip floating={false} sidebarVisible={false} />
    </MemoryRouter>,
  );
  expect(screen.getByRole("button", { name: "Board" }).getAttribute("aria-current")).toBe("page");
  expect(screen.getByRole("button", { name: "Stats" }).getAttribute("aria-current")).toBeNull();
  fireEvent.click(screen.getByRole("button", { name: "Stats" }));
  expect(h.navigate).toHaveBeenCalledExactlyOnceWith("/plugins/acme.kit/stats");
});

it("shows the waiting colour on +N only while a page folded into it has a count", () => {
  // Every box as wide as the strip, so all its items fold.
  vi.spyOn(Element.prototype, "getBoundingClientRect").mockReturnValue(new DOMRect(0, 0, 32, 32));
  h.pages = [page("board", "Board"), page("stats", "Stats")];
  const chip = (count: number) => {
    h.entries = [{ plugin_id: "acme.kit", id: "stats", slot: "page", payload: { aoe: { count, label: "3 waiting" } } }];
    render(
      <MemoryRouter>
        <TopBarPluginStrip floating={false} sidebarVisible={false} />
      </MemoryRouter>,
    );
    const { className, ariaLabel, textContent } = screen.getByTestId("topbar-plugin-more");
    cleanup();
    return [textContent, ariaLabel, className.includes("text-status-waiting-badge-text")];
  };
  expect(chip(0)).toEqual(["+2", "2 more plugin items", false]);
  expect(chip(3)).toEqual(["+2", "2 more plugin items; Stats, 3 waiting", true]);
});

it("lists one drawer row per page, with its title, and navigates on tap", () => {
  h.navigate.mockClear();
  h.pages = [page("board", "Board"), page("stats", "Stats")];
  window.history.pushState({}, "", "/plugins/acme.kit/board");
  render(<PluginPageDrawerRows />);
  const rows = within(screen.getByRole("navigation", { name: "Plugin pages" })).getAllByRole("button");
  expect(rows.map((r) => r.textContent)).toEqual(["Board", "Stats"]);
  expect(rows[0].getAttribute("aria-current")).toBe("page");
  expect(rows[1].getAttribute("aria-current")).toBeNull();
  fireEvent.click(rows[0]);
  expect(h.navigate).toHaveBeenCalledExactlyOnceWith("/plugins/acme.kit/board");
  window.history.pushState({}, "", "/");
});

it("leaves a page whose setting is off out of the header, the sidebar and the drawer", () => {
  const off = (p: PluginPage): PluginPage => ({ ...p, hidden: true });
  const lists = () => {
    const { container, unmount } = render(
      <MemoryRouter>
        <div data-list="header">
          <TopBarPluginStrip floating={false} sidebarVisible={false} />
        </div>
        <div data-list="sidebar">
          <PluginPageSidebarRows compact={false} />
        </div>
        <div data-list="drawer">
          <PluginPageDrawerRows />
        </div>
      </MemoryRouter>,
    );
    const names = [...container.querySelectorAll<HTMLElement>("[data-list]")].map((list) =>
      within(list)
        .queryAllByRole("button")
        .map((b) => b.getAttribute("aria-label") ?? b.textContent),
    );
    unmount();
    return names;
  };
  const board = page("board", "Board");
  const stats = page("stats", "Stats", "sidebar");
  const desk = page("desk", "Desk", "sidebar");
  h.pages = [off(board), off(stats), desk];
  expect(lists()).toEqual([["Desk"], ["Desk"], ["Desk"]]);
  h.pages = [board, { ...stats, hidden: false }, off(desk)];
  expect(lists()).toEqual([["Board", "Stats"], ["Stats"], ["Board", "Stats"]]);
});

it("lists only sidebar pages as sidebar rows, icon only on the compact rail, and navigates on click", () => {
  h.navigate.mockClear();
  h.pages = [page("board", "Board"), page("stats", "Stats", "sidebar")];
  window.history.pushState({}, "", "/plugins/acme.kit/stats");
  const { rerender } = render(<PluginPageSidebarRows compact={false} />);
  const row = screen.getByRole("button");
  expect(row.textContent).toBe("Stats");
  expect(row.getAttribute("aria-label")).toBeNull();
  expect(row.getAttribute("aria-current")).toBe("page");
  expect(row.className).toContain("bg-surface-700/70");
  fireEvent.click(row);
  expect(h.navigate).toHaveBeenCalledExactlyOnceWith("/plugins/acme.kit/stats");

  rerender(<PluginPageSidebarRows compact />);
  const compact = screen.getByRole("button", { name: "Stats" });
  expect(compact.textContent).toBe("");
  expect(compact.getAttribute("aria-current")).toBe("page");
  window.history.pushState({}, "", "/");
});

it("gives a waiting page's icon the colour checked for the sidebar on the compact rail, and for the page in the header", () => {
  h.pages = [{ ...page("desk", "Desk", "sidebar"), icon: null }]; // a named one loads later
  h.entries = [{ plugin_id: "acme.kit", id: "desk", slot: "page", payload: { aoe: { count: 3 } } }];
  render(
    <MemoryRouter>
      <PluginPageSidebarRows compact />
      <TopBarPluginStrip floating={false} sidebarVisible={false} />
    </MemoryRouter>,
  );
  const [rail, header] = screen.getAllByRole("button", { name: "Desk, 3" }).map((b) => b.querySelector("svg")!);
  expect(rail.classList).toContain("text-status-waiting-text");
  expect(header.classList).toContain("text-status-waiting-badge-text");
});

it("ends a sidebar or drawer row with its capped count, the count in the row's name", () => {
  const desk = page("desk", "Desk", "sidebar");
  h.pages = [desk];
  h.entries = [
    { plugin_id: "acme.kit", id: "desk", slot: "page", payload: { aoe: { count: 120, label: "120 waiting" } } },
  ];
  render(
    <>
      <PluginPageSidebarRows compact={false} />
      <PluginPageDrawerRows />
    </>,
  );
  const rows = screen.getAllByRole("button", { name: "Desk, 120 waiting" });
  expect(rows).toHaveLength(2);
  for (const row of rows) {
    const pill = within(row).getByTestId("plugin-page-count");
    expect(pill.textContent).toBe("99+");
    expect(pill.getAttribute("aria-hidden")).toBe("true");
  }
});

it("draws the rows of several pages in the sidebar and the drawer, folds each page's alone, and remembers it", () => {
  h.navigate.mockClear();
  const entry = (id: string, aoe: unknown): PluginUiEntry => ({
    plugin_id: "acme.kit",
    id,
    slot: "page",
    payload: { aoe },
  });
  h.pages = [page("desks", "Desks", "sidebar"), page("feeds", "Feeds", "sidebar")].map((p) => ({
    ...p,
    deep_link: true,
  }));
  h.entries = [
    entry("desks", {
      count: 120,
      label: "120 need you",
      rows: [
        { link: "build", title: "<b>Build</b>", count: 120, label: "120 need you" },
        { link: "docs", title: "Docs", label: "Paused" },
      ],
    }),
    entry("feeds", { rows: [{ link: "news", title: "News", count: 2 }] }),
  ];
  for (const list of [<PluginPageSidebarRows compact={false} />, <PluginPageDrawerRows />]) {
    const names = () => screen.getAllByRole("button").map((b) => b.getAttribute("aria-label") ?? b.textContent);
    const { unmount } = render(list);
    const feeds = ["Feeds", "Feeds rows", "News, 2"];
    expect(names()).toEqual(["Desks", "Desks rows", "<b>Build</b>, 120 need you", "Docs, Paused", ...feeds]);
    expect(within(screen.getByRole("group", { name: "Desks" })).getByTestId("plugin-page-count").textContent).toBe(
      "99+",
    );
    fireEvent.click(screen.getByRole("button", { name: "Docs, Paused" }));
    expect(h.navigate).toHaveBeenLastCalledWith("/plugins/acme.kit/desks?link=docs");

    const fold = screen.getByRole("button", { name: "Desks rows" });
    expect(fold.getAttribute("aria-expanded")).toBe("true");
    fireEvent.click(fold);
    expect(names()).toEqual(["Desks, 120 need you", "Desks rows", ...feeds]);
    unmount();
    render(list);
    expect(screen.getByRole("button", { name: "Desks rows" }).getAttribute("aria-expanded")).toBe("false");
    fireEvent.click(screen.getByRole("button", { name: "Desks rows" }));
    cleanup();
  }
  render(<PluginPageSidebarRows compact />);
  expect(screen.getAllByRole("button").map((b) => b.getAttribute("aria-label"))).toEqual([
    "Desks, 120 need you",
    "Feeds",
  ]);
});
