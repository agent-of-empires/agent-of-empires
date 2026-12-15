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
  window.history.pushState({}, "", "/plugins/acme.kit/stats");
  const { rerender } = render(<PluginPageSidebarRows compact={false} rowClass="row" />);
  const row = screen.getByRole("button");
  expect(row.textContent).toBe("Stats");
  expect(row.getAttribute("aria-label")).toBeNull();
  expect(row.getAttribute("aria-current")).toBe("page");
  expect(row.className).toContain("bg-surface-700/70");
  fireEvent.click(row);
  expect(h.navigate).toHaveBeenCalledExactlyOnceWith("/plugins/acme.kit/stats");

  rerender(<PluginPageSidebarRows compact rowClass="row" />);
  const compact = screen.getByRole("button", { name: "Stats" });
  expect(compact.textContent).toBe("");
  expect(compact.getAttribute("aria-current")).toBe("page");
  window.history.pushState({}, "", "/");
});

it("hands focus from a sidebar row to the page's header button only after the navigation happened", () => {
  h.pages = [page("stats", "Stats", "sidebar")];
  const header = () =>
    render(
      <MemoryRouter initialEntries={["/plugins/acme.kit/stats"]}>
        <PluginPageButtons sidebarVisible={false} />
      </MemoryRouter>,
    );
  const openFromRow = (navigates: boolean, focused = true) => {
    h.navigate.mockImplementationOnce((path: string) => navigates && window.history.pushState({}, "", path));
    const { unmount } = render(<PluginPageSidebarRows compact={false} rowClass="row" />);
    const row = screen.getByRole("button", { name: "Stats" });
    if (focused) row.focus();
    fireEvent.click(row);
    unmount();
  };

  // A row that never held focus owes none.
  window.history.pushState({}, "", "/");
  openFromRow(true, false);
  let view = header();
  expect(document.activeElement).toBe(document.body);
  view.unmount();

  // Refused (unsaved edits): the row stays put, and a header button does not take focus.
  window.history.pushState({}, "", "/");
  h.navigate.mockImplementationOnce(() => {});
  const stayed = render(<PluginPageSidebarRows compact={false} rowClass="row" />);
  const stayedRow = screen.getByRole("button", { name: "Stats" });
  stayedRow.focus();
  fireEvent.click(stayedRow);
  view = header();
  expect(document.activeElement).toBe(stayedRow);
  view.unmount();
  stayed.unmount();

  // Something the user focused keeps focus.
  openFromRow(true);
  const other = document.body.appendChild(document.createElement("input"));
  other.focus();
  view = header();
  expect(document.activeElement).toBe(other);
  view.unmount();
  other.remove();

  // Focus lost with the row lands on the header button, once.
  window.history.pushState({}, "", "/");
  openFromRow(true);
  view = header();
  expect(document.activeElement).toBe(screen.getByRole("button", { name: "Stats" }));
  view.unmount();
  header();
  expect(document.activeElement).toBe(document.body);
  window.history.pushState({}, "", "/");
});

it("hands focus back to the sidebar row when the page closes, and drops a handoff no row claims", async () => {
  h.pages = [page("stats", "Stats", "sidebar")];
  // The page is open with the sidebar hidden; closing it shows the sidebar in the same commit.
  const Chrome = ({ open }: { open: boolean }) => (
    <MemoryRouter initialEntries={["/plugins/acme.kit/stats"]}>
      <PluginPageButtons sidebarVisible={!open} />
      {!open && <PluginPageSidebarRows compact={false} rowClass="row" />}
    </MemoryRouter>
  );
  const view = render(<Chrome open />);
  screen.getByRole("button", { name: "Stats" }).focus();
  view.rerender(<Chrome open={false} />);
  // Only the row is left with that name, the header button having gone.
  expect(document.activeElement).toBe(screen.getByRole("button", { name: "Stats" }));
  view.unmount();

  // The button goes without a row coming back: a row mounted later leaves focus alone.
  const alone = render(
    <MemoryRouter initialEntries={["/plugins/acme.kit/stats"]}>
      <PluginPageButtons sidebarVisible={false} />
    </MemoryRouter>,
  );
  screen.getByRole("button", { name: "Stats" }).focus();
  alone.unmount();
  await Promise.resolve();
  render(<PluginPageSidebarRows compact={false} rowClass="row" />);
  expect(document.activeElement).toBe(document.body);
});

it("keeps focus on the open sidebar row, and moves it when the sidebar hides and shows", () => {
  h.pages = [page("stats", "Stats", "sidebar")];
  window.history.pushState({}, "", "/plugins/acme.kit/stats");
  const Chrome = ({ visible }: { visible: boolean }) => (
    <MemoryRouter initialEntries={["/plugins/acme.kit/stats"]}>
      <PluginPageButtons sidebarVisible={visible} />
      <PluginPageSidebarRows compact={false} rowClass="row" visible={visible} />
    </MemoryRouter>
  );
  const view = render(<Chrome visible />);
  const row = () => screen.getByRole("button", { name: "Stats" });
  row().focus();
  fireEvent.click(row());
  expect(document.activeElement).toBe(row());

  view.rerender(<Chrome visible={false} />);
  const headerButton = screen
    .getAllByRole("button", { name: "Stats" })
    .find((button) => button.getAttribute("aria-label") === "Stats");
  expect(document.activeElement).toBe(headerButton);

  view.rerender(<Chrome visible />);
  expect(document.activeElement).toBe(screen.getByRole("button", { name: "Stats" }));
  view.unmount();
  window.history.pushState({}, "", "/");
});

it("moves focus across a sidebar toggle click, which focuses the toggle before the row unmounts", () => {
  h.pages = [page("stats", "Stats", "sidebar")];
  window.history.pushState({}, "", "/plugins/acme.kit/stats");
  const Chrome = ({ visible }: { visible: boolean }) => (
    <MemoryRouter initialEntries={["/plugins/acme.kit/stats"]}>
      <PluginPageButtons sidebarVisible={visible} />
      <PluginPageSidebarRows compact={false} rowClass="row" visible={visible} />
    </MemoryRouter>
  );
  const view = render(<Chrome visible />);
  const row = () => screen.getByRole("button", { name: "Stats" });
  const toggle = document.body.appendChild(document.createElement("button"));
  toggle.setAttribute("aria-label", "Toggle sidebar");
  row().focus();
  fireEvent.pointerDown(toggle);
  toggle.focus();
  view.rerender(<Chrome visible={false} />);
  const headerButton = screen
    .getAllByRole("button", { name: "Stats" })
    .find((button) => button.getAttribute("aria-label") === "Stats");
  expect(document.activeElement).toBe(headerButton);

  fireEvent.pointerDown(toggle);
  toggle.focus();
  view.rerender(<Chrome visible />);
  expect(document.activeElement).toBe(screen.getByRole("button", { name: "Stats" }));

  // A press that did not start on a page control leaves focus on the toggle.
  const input = document.body.appendChild(document.createElement("input"));
  input.focus();
  fireEvent.pointerDown(toggle);
  toggle.focus();
  view.rerender(<Chrome visible={false} />);
  expect(document.activeElement).toBe(toggle);

  toggle.remove();
  input.remove();
  view.unmount();
  window.history.pushState({}, "", "/");
});
