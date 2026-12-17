// @vitest-environment jsdom

import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { MemoryRouter } from "react-router-dom";
import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from "vitest";
import type { PluginUiEntry } from "../../../lib/api";
import { PluginPaneBody } from "../PluginPane";
import {
  PluginComposerActions,
  PluginComposerStatus,
  PluginDetailBadges,
  PluginHeaderStartSegments,
  PluginHomePanes,
  PluginRowBadges,
  PluginRowColumn,
} from "../PluginSlots";
import { TopBarPluginStrip } from "../TopBarPluginStrip";
import { composerDraftOperation } from "../composerDraftOperation";

const { entriesRef, refreshingRef, revisionRef, generationRef, pokeMock, invokeMock, fetchPaneMock } = vi.hoisted(
  () => ({
    entriesRef: { current: [] as PluginUiEntry[] },
    refreshingRef: { current: false },
    revisionRef: { current: 0 },
    generationRef: { current: 0 },
    pokeMock: vi.fn(),
    fetchPaneMock: vi.fn(async (): Promise<Record<string, unknown> | null> => null),
    invokeMock: vi.fn(async (): Promise<{ baselineRevision: number | null } | null> => ({ baselineRevision: 0 })),
  }),
);
vi.mock("../../../lib/pluginUiContext", () => ({
  usePluginUiEntries: () => entriesRef.current,
  usePluginUiRefreshing: () => refreshingRef.current,
  usePluginUiRevision: () => revisionRef.current,
  usePluginUiGeneration: () => generationRef.current,
  usePluginUiPoke: () => pokeMock,
  usePluginPages: () => null,
}));
vi.mock("../../../lib/api", () => ({ invokePluginAction: invokeMock, fetchPluginPane: fetchPaneMock }));

const pane = (payload: Record<string, unknown>): PluginUiEntry => ({
  plugin_id: "acme.kit",
  slot: "pane",
  id: "p",
  session_id: "s1",
  payload,
});
const renderPane = (payload: Record<string, unknown>) => render(<PluginPaneBody entry={pane(payload)} />);
const renderBlocks = (...blocks: Record<string, unknown>[]) => renderPane({ blocks });
const rowBadge = (payload: Record<string, unknown>, session_id = "s1"): PluginUiEntry => ({
  plugin_id: "acme.kit",
  slot: "row-badge",
  id: "b",
  session_id,
  payload,
});
const REFRESH = { kind: "action", label: "Refresh", method: "github.refresh" };
const renderStatusBar = () =>
  render(
    <MemoryRouter>
      <TopBarPluginStrip floating={false} />
    </MemoryRouter>,
  );
const spinner = (c: HTMLElement) => c.querySelector("svg.animate-spin");

beforeEach(() => {
  entriesRef.current = [];
  refreshingRef.current = false;
  revisionRef.current = 0;
  generationRef.current = 0;
  pokeMock.mockClear();
  fetchPaneMock.mockReset();
  fetchPaneMock.mockResolvedValue(null);
  invokeMock.mockReset();
  invokeMock.mockImplementation(async () => ({ baselineRevision: 0 }));
});

describe("plugin slots", () => {
  it("row-badge renders only the addressed session's entries as safe links with icons", async () => {
    entriesRef.current = [
      rowBadge({ text: "PR #12", icon: "git-pull-request-arrow", href: "https://github.com/o/r/pull/12" }),
      rowBadge({
        items: [
          { icon: "git-pull-request-arrow", tone: "success", href: "https://x/pr/1", tooltip: "PR #1" },
          { icon: "git-pull-request-draft", tone: "warn", href: "https://x/pr/2", tooltip: "PR #2" },
        ],
      }),
      rowBadge({ text: "other" }, "s2"),
    ];
    const { container } = render(<PluginRowBadges sessionId="s1" />);
    expect(screen.queryByText("other")).toBeNull();
    const link = screen.getByRole("link", { name: /PR #12/ });
    expect(link.getAttribute("href")).toBe("https://github.com/o/r/pull/12");
    expect(link.getAttribute("target")).toBe("_blank");
    expect(link.getAttribute("rel")).toContain("noopener");
    // Items render one icon-only link each, named by tooltip and not truncated.
    const item = screen.getByRole("link", { name: "PR #2" });
    expect(item.getAttribute("href")).toBe("https://x/pr/2");
    expect(item.className).not.toContain("truncate");
    expect(item.className).toContain("shrink-0");
    await waitFor(() => expect(container.querySelectorAll("svg")).toHaveLength(3));
  });

  it("row-badge link click does not bubble to an ancestor's onClick", () => {
    entriesRef.current = [
      rowBadge({ text: "PR #12", icon: "git-pull-request-arrow", href: "https://github.com/o/r/pull/12" }),
    ];
    const rowClick = vi.fn();
    render(
      <div onClick={rowClick}>
        <PluginRowBadges sessionId="s1" />
      </div>,
    );
    fireEvent.click(screen.getByRole("link", { name: /PR #12/ }));
    expect(rowClick).not.toHaveBeenCalled();
  });

  it("row-badge with an unknown icon or unsafe href renders plain text", () => {
    entriesRef.current = [
      rowBadge({ items: [{ text: "evil", icon: "not-a-real-icon", href: "javascript:alert(1)" }] }),
    ];
    const { container } = render(<PluginRowBadges sessionId="s1" />);
    expect(screen.getByText("evil")).toBeTruthy();
    expect(screen.queryByRole("link")).toBeNull();
    expect(container.querySelector("svg")).toBeNull();
  });

  it("row-badge empty items clears the row", () => {
    entriesRef.current = [rowBadge({ items: [] })];
    const { container } = render(<PluginRowBadges sessionId="s1" />);
    expect(container.querySelector("a, span")).toBeNull();
  });

  it("row-column renders an href as a safe link that does not bubble", () => {
    const column = (id: string, payload: Record<string, unknown>): PluginUiEntry => ({
      plugin_id: "acme.linear",
      plugin_name: "Linear",
      slot: "row-column",
      id,
      session_id: "s1",
      payload,
    });
    entriesRef.current = [
      column("issue", {
        text: "In Progress",
        href: "https://linear.example/issue/1",
        tooltip: "ENG-1",
      }),
      column("unsafe", { text: "Unsafe", href: "javascript:alert(1)" }),
    ];
    const rowClick = vi.fn();
    render(
      <div onClick={rowClick}>
        <PluginRowColumn sessionId="s1" />
      </div>,
    );
    const link = screen.getByRole("link", { name: "In Progress" });
    expect(link.getAttribute("href")).toBe("https://linear.example/issue/1");
    expect(link.getAttribute("target")).toBe("_blank");
    expect(link.getAttribute("title")).toBe("ENG-1");
    fireEvent.click(link);
    expect(rowClick).not.toHaveBeenCalled();
    expect(screen.getByText("Unsafe").closest("a")).toBeNull();
  });

  describe("grouped badge items", () => {
    const usage = (text: string, extra: Record<string, unknown> = {}) => ({ text, group: "usage", ...extra });
    const statusBar = (payload: Record<string, unknown>): PluginUiEntry => ({
      plugin_id: "acme.kit",
      slot: "status-bar",
      id: "u",
      payload,
    });

    it("collapses a group into one chip that cycles on click and wraps", () => {
      entriesRef.current = [statusBar({ items: [usage("5h 40%"), usage("7d 12%"), usage("opus 3%")] })];
      renderStatusBar();
      const chip = () => screen.getByRole("button");
      expect(chip().textContent).toContain("5h 40%");
      expect(screen.queryByText("7d 12%")).toBeNull();
      fireEvent.click(chip());
      expect(chip().textContent).toContain("7d 12%");
      fireEvent.click(chip());
      fireEvent.click(chip());
      expect(chip().textContent).toContain("5h 40%");
    });

    it("renders ungrouped items as separate chips beside a cycling group", () => {
      entriesRef.current = [rowBadge({ items: [{ text: "stale" }, usage("5h 40%"), usage("7d 12%"), { text: "ci" }] })];
      render(<PluginRowBadges sessionId="s1" />);
      expect(screen.getByText("stale")).toBeTruthy();
      expect(screen.getByText("ci")).toBeTruthy();
      expect(screen.getAllByRole("button")).toHaveLength(1);
    });

    it("keeps independent groups independent", () => {
      entriesRef.current = [
        rowBadge({
          items: [usage("5h"), usage("7d"), { text: "a1", group: "ci" }, { text: "a2", group: "ci" }],
        }),
      ];
      render(<PluginRowBadges sessionId="s1" />);
      const [first] = screen.getAllByRole("button");
      fireEvent.click(first);
      expect(screen.getByText("7d")).toBeTruthy();
      expect(screen.getByText("a1")).toBeTruthy();
    });

    it("a single-member group is a plain chip, and a cycling chip ignores href", () => {
      entriesRef.current = [
        rowBadge({
          items: [
            { text: "solo", group: "one", href: "https://x/solo" },
            usage("5h", { href: "https://x/5h" }),
            usage("7d"),
          ],
        }),
      ];
      render(<PluginRowBadges sessionId="s1" />);
      expect(screen.getByRole("link", { name: "solo" })).toBeTruthy();
      expect(screen.getAllByRole("button")).toHaveLength(1);
      expect(screen.getAllByRole("link")).toHaveLength(1);
    });

    it("clamps the position when a re-push shrinks the group and does not bubble the click", () => {
      entriesRef.current = [rowBadge({ items: [usage("a"), usage("b"), usage("c")] })];
      const rowClick = vi.fn();
      const view = render(
        <div onClick={rowClick}>
          <PluginRowBadges sessionId="s1" />
        </div>,
      );
      // fireEvent returns false when the click default action (an enclosing row link navigation) was prevented.
      expect(fireEvent.click(screen.getByRole("button"))).toBe(false);
      fireEvent.click(screen.getByRole("button"));
      expect(screen.getByRole("button").textContent).toContain("c");
      expect(rowClick).not.toHaveBeenCalled();
      entriesRef.current = [rowBadge({ items: [usage("a"), usage("b")] })];
      view.rerender(
        <div onClick={rowClick}>
          <PluginRowBadges sessionId="s1" />
        </div>,
      );
      expect(screen.getByRole("button").textContent).toBe("a");
    });

    it("copies of one badge share its position while any is mounted", () => {
      entriesRef.current = [rowBadge({ items: [usage("a"), usage("b"), usage("c")] })];
      const both = (second: boolean) => (
        <>
          <span data-testid="one">
            <PluginRowBadges sessionId="s1" />
          </span>
          {second && (
            <span data-testid="two">
              <PluginRowBadges sessionId="s1" />
            </span>
          )}
        </>
      );
      const text = (id: string) => screen.getByTestId(id).textContent;
      const view = render(both(true));
      fireEvent.click(screen.getByTestId("two").querySelector("button")!);
      expect([text("one"), text("two")]).toEqual(["b", "b"]);
      view.rerender(both(false));
      view.rerender(both(true));
      expect(text("two")).toBe("b");
      view.unmount();
      render(both(false));
      expect(text("one")).toBe("a");
    });

    it("skips members that render nothing so the group keeps a working control", () => {
      const cases: [string, Record<string, unknown>[]][] = [
        ["empty first", [{ group: "usage" }, usage("a"), usage("b")]],
        ["empty middle", [usage("a"), { group: "usage" }, usage("b")]],
        ["unknown icon without text", [usage("a"), { icon: "not-a-real-icon", group: "usage" }, usage("b")]],
        ["whitespace-only text", [usage("a"), { text: "   ", group: "usage" }, usage("b")]],
      ];
      for (const [name, items] of cases) {
        entriesRef.current = [rowBadge({ items })];
        const { unmount } = render(<PluginRowBadges sessionId="s1" />);
        const seen: string[] = [];
        for (let i = 0; i < 3; i++) {
          const button = screen.getByRole("button", { name: undefined });
          seen.push(button.textContent ?? "");
          fireEvent.click(button);
        }
        expect(seen, name).toEqual(["a", "b", "a"]);
        unmount();
      }
    });

    it("a group left with one renderable member is a plain chip", () => {
      entriesRef.current = [rowBadge({ items: [{ group: "usage" }, usage("only")] })];
      render(<PluginRowBadges sessionId="s1" />);
      expect(screen.queryByRole("button")).toBeNull();
      expect(screen.getByText("only")).toBeTruthy();
    });

    it("names an icon-only cycling button by its group and position", () => {
      entriesRef.current = [
        rowBadge({
          items: [
            { icon: "gauge", group: "usage" },
            { icon: "clock", group: "usage" },
          ],
        }),
      ];
      render(<PluginRowBadges sessionId="s1" />);
      const button = screen.getByRole("button", { name: "usage (1/2)" });
      fireEvent.click(button);
      expect(screen.getByRole("button", { name: "usage (2/2)" })).toBeTruthy();
    });

    it("status-bar explicit empty items hides the badge even with top-level text", () => {
      entriesRef.current = [statusBar({ text: "fallback", items: [] })];
      const { container } = renderStatusBar();
      expect(screen.queryByText("fallback")).toBeNull();
      expect(container.querySelector("[data-plugin-slot], button")).toBeNull();
    });

    it("detail-badge orders by payload order, then snapshot order", () => {
      const badge = (id: string, order?: number): PluginUiEntry => ({
        plugin_id: "acme.kit",
        slot: "detail-badge",
        id,
        session_id: "s1",
        payload: { text: id, ...(order === undefined ? {} : { order }) },
      });
      entriesRef.current = [badge("a"), badge("b", -1), badge("c", 5)];
      const { container } = render(<PluginDetailBadges sessionId="s1" />);
      expect([...container.querySelectorAll("[data-plugin-slot]")].map((n) => n.textContent)).toEqual(["b", "a", "c"]);
    });

    it("composer-status orders by payload order and shows only the addressed session", () => {
      const status = (id: string, session_id: string, order?: number): PluginUiEntry => ({
        plugin_id: "acme.kit",
        slot: "composer-status",
        id,
        session_id,
        payload: { text: id, ...(order === undefined ? {} : { order }) },
      });
      entriesRef.current = [status("a", "s1"), status("b", "s1", -1), status("other", "s2")];
      const { container } = render(<PluginComposerStatus sessionId="s1" />);
      expect([...container.querySelectorAll("[data-plugin-slot]")].map((n) => n.textContent)).toEqual(["b", "a"]);
      cleanup();
      entriesRef.current = [
        {
          plugin_id: "acme.kit",
          slot: "composer-status",
          id: "i",
          session_id: "s1",
          payload: { items: [{ text: "x" }, { text: "y" }] },
        },
      ];
      render(<PluginComposerStatus sessionId="s1" />);
      expect(screen.getByText("x")).toBeTruthy();
      expect(screen.getByText("y")).toBeTruthy();
      cleanup();
      entriesRef.current = [status("other", "s2")];
      expect(render(<PluginComposerStatus sessionId="s1" />).container.firstChild).toBeNull();
    });

    it("resets a detail group's position when the addressed session changes", () => {
      const badge = (session_id: string): PluginUiEntry => ({
        plugin_id: "acme.kit",
        slot: "detail-badge",
        id: "d",
        session_id,
        payload: { items: [usage(session_id + " first"), usage(session_id + " second")] },
      });
      entriesRef.current = [badge("s1"), badge("s2")];
      const view = render(<PluginDetailBadges sessionId="s1" />);
      fireEvent.click(screen.getByRole("button"));
      expect(screen.getByRole("button").textContent).toBe("s1 second");
      view.rerender(<PluginDetailBadges sessionId="s2" />);
      expect(screen.getByRole("button").textContent).toBe("s2 first");
      expect(invokeMock).not.toHaveBeenCalled();
      expect(pokeMock).not.toHaveBeenCalled();
    });
  });

  it("header-start and status-bar chips order by payload order, then snapshot order", () => {
    const chip = (slot: "header-start" | "status-bar", id: string, order?: number): PluginUiEntry => ({
      plugin_id: "acme.kit",
      slot,
      id,
      payload: { text: id, ...(order === undefined ? {} : { order }) },
    });
    entriesRef.current = [
      chip("header-start", "a"),
      chip("header-start", "b", -1),
      chip("header-start", "c", 5),
      chip("status-bar", "d", -9),
      chip("status-bar", "e", 5),
      chip("status-bar", "f"),
    ];
    const { container } = render(<PluginHeaderStartSegments />);
    const texts = [...container.querySelectorAll("[data-plugin-slot]")].map((n) => n.textContent);
    expect(texts).toEqual(["b", "a", "c"]);
    const statusBar = renderStatusBar();
    expect([...statusBar.container.querySelectorAll("[data-plugin-slot]")].map((n) => n.textContent)).toEqual([
      "d",
      "f",
      "e",
    ]);
  });

  it("home-pane renders blocks, and the simple form's title only once", () => {
    entriesRef.current = [
      {
        plugin_id: "acme.diag",
        slot: "home-pane",
        id: "m",
        payload: { title: "memory", blocks: [{ kind: "sparkline", values: [1, 2, 3] }] },
      },
      { plugin_id: "acme.disk", slot: "home-pane", id: "d", payload: { title: "Disk", body: "42% used" } },
    ];
    render(<PluginHomePanes />);
    expect(screen.getByText("memory")).toBeTruthy();
    expect(screen.getByTestId("plugin-pane-sparkline")).toBeTruthy();
    expect(screen.getAllByText("Disk")).toHaveLength(1);
    expect(screen.getByText("42% used")).toBeTruthy();
  });

  it("a home-pane title links to an allowed href, in place for a dashboard route", () => {
    const entry = (id: string, title: string, href?: string): PluginUiEntry => ({
      plugin_id: "acme.diag",
      slot: "home-pane",
      id,
      payload: { title, body: "ok", ...(href === undefined ? {} : { href }) },
    });
    entriesRef.current = [
      entry("a", "Board", "/plugins/acme.diag/board?link=a1"),
      entry("b", "Docs", "https://example.com/docs"),
      entry("c", "Script", "javascript:alert(1)"),
      entry("d", "Plain"),
    ];
    render(<PluginHomePanes />);

    const board = screen.getByRole("link", { name: "Board" });
    expect(board.getAttribute("href")).toBe("/plugins/acme.diag/board?link=a1");
    expect(board.getAttribute("target")).toBeNull();
    // fireEvent returns false when the click was taken over, so the browser does not reload the app.
    expect(fireEvent.click(board)).toBe(false);
    expect(fireEvent.click(board, { ctrlKey: true })).toBe(true);

    const docs = screen.getByRole("link", { name: "Docs" });
    expect(docs.getAttribute("target")).toBe("_blank");
    expect(docs.getAttribute("rel")).toBe("noopener noreferrer");

    expect(screen.getAllByRole("link")).toEqual([board, docs]);
    expect(screen.getByText("Script")).toBeTruthy();
    expect(screen.getByText("Plain")).toBeTruthy();
  });

  it("composer action forwards a composer snapshot to the worker", async () => {
    entriesRef.current = [
      {
        plugin_id: "acme.voice",
        slot: "composer-action",
        id: "dictate",
        session_id: "s1",
        payload: { label: "Voice", method: "voice.start", icon: "mic" },
      },
    ];
    const getSnapshot = () => ({ text: "hello", selectionStart: 1, selectionEnd: 5 });
    render(<PluginComposerActions sessionId="s1" getSnapshot={getSnapshot} />);
    fireEvent.click(screen.getByTestId("plugin-composer-action"));
    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith("acme.voice", "voice.start", "s1", {
        composer: { text: "hello", selection_start: 1, selection_end: 5 },
      }),
    );
    expect(pokeMock).toHaveBeenCalled();
  });

  it.each([
    [
      { kind: "insert-text", id: "op-1", text: "hello" },
      { id: "op-1", operation: { kind: "insert-text", text: "hello" } },
    ],
    [
      { kind: "set-text", id: "op-2", text: "" },
      { id: "op-2", operation: { kind: "set-text", text: "" } },
    ],
    [{ kind: "bad", id: "op-2", text: "hello" }, null],
  ])("composerDraftOperation parses %j", (draft_operation, expected) => {
    const entry: PluginUiEntry = { plugin_id: "a", slot: "composer-action", id: "d", payload: { draft_operation } };
    expect(composerDraftOperation(entry)).toEqual(expected);
  });
});

describe("pane actions", () => {
  it("forwards the named worker method with empty params", async () => {
    renderBlocks(REFRESH);
    const btn = screen.getByTestId("plugin-pane-action");
    expect(btn.textContent).toContain("Refresh");
    fireEvent.click(btn);
    await waitFor(() => expect(invokeMock).toHaveBeenCalledWith("acme.kit", "github.refresh", "s1", {}));
  });

  it("holds the spinner until the plugin revision advances, not just until the POST resolves", async () => {
    revisionRef.current = 7;
    invokeMock.mockImplementationOnce(async () => ({ baselineRevision: 7 }));
    const entry = pane({ blocks: [REFRESH] });
    const { container, rerender } = render(<PluginPaneBody entry={entry} />);
    const btn = screen.getByTestId("plugin-pane-action") as HTMLButtonElement;
    fireEvent.click(btn);
    await waitFor(() => expect(pokeMock).toHaveBeenCalled());
    expect(spinner(container)).toBeTruthy();
    expect(btn.getAttribute("aria-busy")).toBe("true");
    expect(btn.disabled).toBe(true);

    revisionRef.current = 8;
    rerender(<PluginPaneBody entry={entry} />);
    await waitFor(() => expect(spinner(container)).toBeNull());
    expect(btn.getAttribute("aria-busy")).toBeNull();
    expect(btn.disabled).toBe(false);
  });

  it("clears a stuck spinner after the timeout when no fresh state arrives", async () => {
    vi.useFakeTimers();
    try {
      revisionRef.current = 3;
      invokeMock.mockImplementationOnce(async () => ({ baselineRevision: 3 }));
      const { container } = renderBlocks(REFRESH);
      const btn = screen.getByTestId("plugin-pane-action") as HTMLButtonElement;
      await act(async () => {
        fireEvent.click(btn);
      });
      expect(spinner(container)).toBeTruthy();
      await act(async () => {
        await vi.advanceTimersByTimeAsync(15000);
      });
      expect(spinner(container)).toBeNull();
      expect(btn.disabled).toBe(false);
    } finally {
      vi.useRealTimers();
    }
  });

  it.each([
    ["the daemon omits a baseline", { baselineRevision: null }],
    ["the POST fails", null],
  ])("clears once the POST settles when %s", async (_, result) => {
    invokeMock.mockImplementationOnce(async () => result);
    const { container } = renderBlocks(REFRESH);
    const btn = screen.getByTestId("plugin-pane-action") as HTMLButtonElement;
    fireEvent.click(btn);
    await waitFor(() => expect(invokeMock).toHaveBeenCalled());
    await waitFor(() => {
      expect(spinner(container)).toBeNull();
      expect(btn.disabled).toBe(false);
    });
  });

  it("a callout stretches its actions; a disabled action never posts", () => {
    renderBlocks({
      kind: "callout",
      tone: "danger",
      icon: "circle-x",
      title: "2 required checks failing",
      detail: "Merging is blocked until Clippy passes.",
      actions: [{ kind: "action", label: "Merge blocked", method: "gh.merge", disabled: true }],
    });
    expect(screen.getByText("2 required checks failing")).toBeTruthy();
    expect(screen.getByText("Merging is blocked until Clippy passes.")).toBeTruthy();
    const button = screen.getByTestId("plugin-pane-action") as HTMLButtonElement;
    expect(button.disabled).toBe(true);
    fireEvent.click(button);
    expect(invokeMock).not.toHaveBeenCalled();
  });

  it("an action with an href and no method links out instead of posting", () => {
    renderBlocks({
      kind: "action",
      label: "Squash and merge",
      href: "https://github.com/o/r/pull/1",
      variant: "primary",
    });
    const link = screen.getByRole("link", { name: /Squash and merge/ });
    expect(link.getAttribute("href")).toBe("https://github.com/o/r/pull/1");
    expect(invokeMock).not.toHaveBeenCalled();
  });

  it("a row with a method posts its params, marks selection, and keeps its href as a separate link", async () => {
    renderBlocks({
      kind: "row",
      prefix: "#3231",
      label: "fix(update): warn when daemon is stale",
      sublabel: "japanese · njbrake",
      method: "gh.select_pr",
      params: { repo: "o/r", number: 3231 },
      selected: true,
      href: "https://github.com/o/r/pull/3231",
      badges: [{ icon: "circle-x", tone: "danger", tooltip: "CI failing" }],
    });
    const button = screen.getByRole("button", { name: /fix\(update\)/ });
    expect(button.getAttribute("aria-pressed")).toBe("true");
    const link = screen.getByRole("link", { name: /Open .* externally/ });
    expect(link.getAttribute("href")).toBe("https://github.com/o/r/pull/3231");
    expect(screen.getByLabelText("CI failing")).toBeTruthy();
    await act(async () => {
      fireEvent.click(button);
    });
    await waitFor(() =>
      expect(invokeMock).toHaveBeenCalledWith("acme.kit", "gh.select_pr", "s1", { repo: "o/r", number: 3231 }),
    );
  });
});

describe("pane blocks", () => {
  it.each([
    ["action without a method", { blocks: [{ kind: "action", label: "Refresh" }] }, "plugin-pane-action"],
    ["callout without title or detail", { blocks: [{ kind: "callout", tone: "danger" }] }, "plugin-pane-callout"],
    ["bar without a positive segment", { blocks: [{ kind: "bar", segments: [{ value: 0 }] }] }, "plugin-pane-bar"],
    ["columns without children", { blocks: [{ kind: "columns", children: [] }] }, "plugin-pane-columns"],
    ["empty footer", { blocks: [{ kind: "heading", text: "GitHub" }], footer: {} }, "plugin-pane-footer"],
  ])("%s renders nothing", (_, payload, testId) => {
    renderPane(payload);
    expect(screen.queryByTestId(testId)).toBeNull();
  });

  it("renders the simple title/body form and a refresh indicator only while polling", () => {
    const entry = pane({ title: "Logs", body: "tail..." });
    refreshingRef.current = true;
    const { rerender } = render(<PluginPaneBody entry={entry} />);
    expect(screen.getByText("Logs")).toBeTruthy();
    expect(screen.getByText("tail...")).toBeTruthy();
    expect(screen.getByTestId("plugin-pane-refreshing")).toBeTruthy();
    refreshingRef.current = false;
    rerender(<PluginPaneBody entry={{ ...entry, payload: { ...entry.payload } }} />);
    expect(screen.queryByTestId("plugin-pane-refreshing")).toBeNull();
  });

  it("overlays the refresh indicator outside the scroll flow so content does not shift", () => {
    refreshingRef.current = true;
    renderBlocks({ kind: "heading", text: "GitHub" });
    const indicator = screen.getByTestId("plugin-pane-refreshing");
    expect(screen.getByRole("status", { name: "Refreshing" })).toBe(indicator);
    expect(indicator.textContent).toBe("");
    const scroller = screen.getByText("GitHub").closest(".overflow-auto");
    expect(scroller).toBeTruthy();
    expect(scroller?.contains(indicator)).toBe(false);
    expect(indicator.parentElement?.className).toContain("relative");
    expect(indicator.parentElement?.contains(scroller)).toBe(true);
  });

  it("renders heading, linked row, note, divider and skips unknown kinds", () => {
    const { container } = renderBlocks(
      { kind: "heading", text: "GitHub" },
      {
        kind: "row",
        icon: "git-pull-request-arrow",
        tone: "success",
        label: "nexus",
        value: "PR #12",
        sublabel: "o/nexus",
        href: "https://github.com/o/nexus/pull/12",
      },
      { kind: "note", text: "3 repos have no open PR", tone: "neutral" },
      { kind: "divider" },
      { kind: "some-future-kind", payload: { nested: true } },
    );
    expect(screen.getByText("GitHub")).toBeTruthy();
    expect(screen.getByText("3 repos have no open PR")).toBeTruthy();
    const link = screen.getByRole("link", { name: /nexus/ });
    expect(link.getAttribute("href")).toBe("https://github.com/o/nexus/pull/12");
    expect(container.querySelector("hr")).toBeTruthy();
  });

  it("a row tints via a validated hex color only; prefix-only and avatar rows render", () => {
    renderBlocks(
      { kind: "row", icon: "git-merge", label: "nexus", value: "MERGED #12", color: "#8957e5" },
      { kind: "row", label: "other", value: "open", color: "javascript:alert(1)" },
      { kind: "row", prefix: "◉", tone: "success" },
      { kind: "row", label: "Nate Brake", value: "approved", avatar: "NB" },
    );
    expect(screen.getByText("MERGED #12").style.color).toBe("rgb(137, 87, 229)");
    expect(screen.getByText("open").style.color).toBe("");
    expect(screen.getByText("◉")).toBeTruthy();
    expect(screen.getByText("NB")).toBeTruthy();
    expect(screen.getByText("approved").className).toContain("ml-auto");
  });

  it("sparkline colors each segment by the band its right-hand value reaches", () => {
    const bands = [
      { at: 70, tone: "warn" },
      { at: 90, tone: "danger" },
    ];
    const { container } = renderBlocks({ kind: "sparkline", values: [10, 70, 95], max: 100, bands });
    const lines = container.querySelectorAll("line");
    expect(lines).toHaveLength(2);
    expect(lines[0]!.getAttribute("class")).toContain("text-status-waiting");
    expect(lines[1]!.getAttribute("class")).toContain("text-status-error");
  });

  describe("markdown block", () => {
    // Preload the lazy renderer so the first case does not race a cold import against findBy's timeout.
    beforeAll(() => import("../BlockMarkdown"));
    // The markdown renderer is a lazy chunk, so wait for it to mount.
    const md = async (text: string, extra: Record<string, unknown> = {}) => {
      const result = renderBlocks({ kind: "markdown", text, ...extra });
      await screen.findByTestId("plugin-pane-markdown");
      return result;
    };

    it("renders GitHub-flavoured syntax", async () => {
      const { container } = await md(
        [
          "# Title",
          "",
          "some *em* and **strong** and `inline`",
          "",
          "- [x] done",
          "- [ ] todo",
          "",
          "1. one",
          "",
          "> quoted",
          "",
          "```rs",
          "let x = 1;",
          "```",
          "",
          "| a | b |",
          "|---|---|",
          "| 1 | 2 |",
        ].join("\n"),
      );
      expect(screen.getByRole("heading", { level: 1 }).textContent).toBe("Title");
      expect(container.querySelector("em")?.textContent).toBe("em");
      expect(container.querySelector("strong")?.textContent).toBe("strong");
      expect(container.querySelector("p code")?.textContent).toBe("inline");
      expect(container.querySelectorAll("ul li")).toHaveLength(2);
      expect(container.querySelectorAll("input[type=checkbox]")).toHaveLength(2);
      expect(container.querySelector("ol li")?.textContent).toBe("one");
      expect(container.querySelector("blockquote")?.textContent).toContain("quoted");
      expect(container.querySelector("pre code")?.textContent).toContain("let x = 1;");
      expect(container.querySelectorAll("table td")).toHaveLength(2);
    });

    it("links follow the row href policy", async () => {
      const { container } = await md(
        "[ext](https://example.com/x) [int](/session/abc) [js](javascript:alert(1)) [proto](//evil.com) [data](data:text/html,x)",
      );
      const ext = screen.getByText("ext").closest("a")!;
      expect(ext.getAttribute("href")).toBe("https://example.com/x");
      expect(ext.getAttribute("target")).toBe("_blank");
      expect(ext.getAttribute("rel")).toBe("noopener noreferrer");
      const int = screen.getByText("int").closest("a")!;
      expect(int.getAttribute("href")).toBe("/session/abc");
      expect(int.getAttribute("target")).toBeNull();
      // The rejected links survive as plain text, not anchors.
      expect(container.textContent).toContain("js proto data");
      expect(container.querySelectorAll("a")).toHaveLength(2);
    });

    it("strips raw HTML, comments and details, keeping inner markdown", async () => {
      const { container } = await md(
        '<script>alert(1)</script>\n\n<!-- hidden note -->\n\n<details><summary>sum</summary>\n\n**inner**\n\n</details>\n\nx <b onclick="y()">bold</b> <img src="https://evil.test/p.png">',
      );
      expect(container.querySelector("script, details, summary, b, img")).toBeNull();
      expect(container.innerHTML).not.toContain("hidden note");
      expect(container.innerHTML).not.toContain("alert(1)");
      expect(container.innerHTML).not.toContain("onclick");
      expect(container.querySelector("strong")?.textContent).toBe("inner");
    });

    it("drops details content that has no blank line after the tag, as one HTML block", async () => {
      const { container } = await md("<details>\n**inner**\n</details>\n\nafter");
      expect(container.querySelector("details, strong")).toBeNull();
      expect(container.textContent?.trim()).toBe("after");
    });

    it("renders a markdown image as its alt text, never loading the URL", async () => {
      const { container } = await md("![the logo](https://evil.test/p.png)");
      expect(container.querySelector("img")).toBeNull();
      expect(screen.getByText("the logo")).toBeTruthy();
    });

    it("renders a markdown image without alt text as nothing", async () => {
      const { container } = await md("before ![](https://evil.test/p.png) after");
      expect(container.querySelector("img")).toBeNull();
      expect(container.textContent).toBe("before  after");
    });

    it("tints with tone and drops a block without text", async () => {
      const { container } = await md("warned", { tone: "warn" });
      expect(container.querySelector("[data-testid='plugin-pane-markdown']")?.className).toContain(
        "text-status-waiting",
      );
      // The conversation-sized `acp-markdown-body` would override the pane's compact `text-meta`.
      expect(container.querySelector("[data-testid='plugin-pane-markdown']")?.className).not.toContain(
        "acp-markdown-body",
      );
      const empty = renderBlocks({ kind: "markdown" }, { kind: "markdown", text: 7 });
      expect(empty.container.querySelector("[data-testid='plugin-pane-markdown']")).toBeNull();
    });
  });

  it("a bar sizes segments proportionally and drops non-positive values", () => {
    const { container } = renderBlocks({
      kind: "bar",
      caption: "18 files",
      segments: [
        { value: 750, tone: "success" },
        { value: 250, tone: "danger" },
        { value: 0, tone: "warn" },
        { tone: "info" },
      ],
    });
    const spans = Array.from(container.querySelectorAll<HTMLElement>("[data-testid='plugin-pane-bar'] > div > span"));
    expect(spans.map((s) => s.style.width)).toEqual(["75%", "25%"]);
    expect(screen.getByText("18 files")).toBeTruthy();
  });

  it("columns lay children side by side, and a lone child spans the full width", () => {
    const two = renderBlocks({
      kind: "columns",
      children: [
        {
          kind: "section",
          title: "DIFF",
          value: "SUM-001",
          children: [{ kind: "row", value: "+842 -317", color: "#00ff00" }],
        },
        {
          kind: "section",
          title: "LINKED",
          children: [
            {
              kind: "row",
              prefix: "#3180",
              label: "Stale daemon",
              badges: [{ text: "LONGBADGE", color: "#ff0000" }],
            },
          ],
        },
      ],
    });
    expect(two.getByTestId("plugin-pane-columns").classList.contains("grid-cols-2")).toBe(true);
    expect(two.getByTestId("plugin-pane-columns").classList.contains("sm:grid-cols-2")).toBe(false);
    expect(screen.getByText("Stale daemon").className).toContain("wrap-anywhere");
    expect(screen.getByText("+842 -317").className).toContain("wrap-anywhere");
    expect(screen.getByText("+842 -317").className).not.toContain("shrink-0");
    expect(screen.getByText("+842 -317").style.color).toBe("rgb(0, 255, 0)");
    expect(screen.getByText("SUM-001").className).toContain("wrap-anywhere");
    expect(screen.getByText("#3180").className).toContain("wrap-anywhere");
    expect(screen.getByText("LONGBADGE").className).toContain("wrap-anywhere");
    expect(screen.getByText("LONGBADGE").style.color).toBe("rgb(255, 0, 0)");
    two.unmount();
    const one = renderBlocks({ kind: "columns", children: [{ kind: "section", title: "DIFF" }] });
    expect(one.getByTestId("plugin-pane-columns").classList.contains("grid-cols-1")).toBe(true);
    one.unmount();
    renderBlocks({
      kind: "columns",
      children: [
        {
          kind: "section",
          title: "DIFF",
          value: "SEC-1",
          children: [{ kind: "row", prefix: "#99", label: "Solo row", value: "42", badges: [{ text: "B1" }] }],
        },
      ],
    });
    expect(screen.getByText("Solo row").className).toContain("truncate");
    expect(screen.getByText("42").className).toContain("shrink-0");
    expect(screen.getByText("#99").className).toContain("shrink-0");
    expect(screen.getByText("SEC-1").className).not.toContain("wrap-anywhere");
    expect(screen.getByText("B1").className).not.toContain("wrap-anywhere");
  });

  it("a single-child columns block inherits wrap from an outer column instead of resetting to truncate", () => {
    renderBlocks({
      kind: "columns",
      children: [
        {
          kind: "section",
          title: "NESTED",
          children: [{ kind: "columns", children: [{ kind: "row", label: "Nested row" }] }],
        },
        { kind: "section", title: "OTHER" },
      ],
    });
    expect(screen.getByText("Nested row").className).toContain("wrap-anywhere");
  });

  it("collapsible sections render uncontrolled details; plain sections stay <section>", () => {
    const blocks = [
      { kind: "section", title: "Checks: passing", collapsible: true, children: [{ kind: "note", text: "ci" }] },
      {
        kind: "section",
        title: "Unresolved",
        collapsible: true,
        collapsed: true,
        children: [{ kind: "note", text: "cmt" }],
      },
      { kind: "section", title: "Plain", children: [{ kind: "note", text: "x" }] },
    ];
    const entry = pane({ blocks });
    const { container, rerender } = render(<PluginPaneBody entry={entry} />);
    const details = container.querySelectorAll("details");
    expect([...details].map((d) => d.open)).toEqual([true, false]);
    expect(screen.getByText("cmt")).toBeTruthy();
    expect(container.querySelector("section")).toBeTruthy();
    // A re-push must not undo the user's fold.
    details[0]!.open = false;
    rerender(<PluginPaneBody entry={{ ...entry, payload: { ...entry.payload } }} />);
    expect(container.querySelector("details")!.open).toBe(false);
  });

  it("a long comment body is clamped with a more/less toggle", () => {
    const longBody = "x".repeat(250);
    renderBlocks({ kind: "comment", author: "bob", body: longBody });
    const body = screen.getByText(longBody);
    const toggle = screen.getByTestId("plugin-comment-toggle");
    expect(body.className).toContain("line-clamp-3");
    expect(toggle.textContent).toBe("more");
    expect(toggle.getAttribute("aria-expanded")).toBe("false");
    expect(body.id).toBeTruthy();
    expect(toggle.getAttribute("aria-controls")).toBe(body.id);
    fireEvent.click(toggle);
    expect(body.className).not.toContain("line-clamp-3");
    expect(toggle.textContent).toBe("less");
    expect(toggle.getAttribute("aria-expanded")).toBe("true");
    fireEvent.click(toggle);
    expect(body.className).toContain("line-clamp-3");
  });

  it("keeps a failed markdown chunk local to its block", async () => {
    // A fresh module graph: the shared one already resolved the real chunk.
    vi.resetModules();
    vi.doMock("../BlockMarkdown", () => {
      throw new Error("chunk failed");
    });
    const errSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    const { PluginPaneBody: Fresh } = await import("../PluginPane");
    render(
      <Fresh
        entry={pane({
          blocks: [
            { kind: "heading", text: "GitHub" },
            { kind: "markdown", text: "hi" },
          ],
        })}
      />,
    );
    expect(await screen.findByText("Couldn't load this view.")).toBeTruthy();
    expect(screen.getByText("GitHub")).toBeTruthy();
    vi.doUnmock("../BlockMarkdown");
    errSpy.mockRestore();
  });
});

describe("lazy pane", () => {
  const stub = (): PluginUiEntry => ({ ...pane({ title: "Stub title" }), lazy: true });
  const content = (text: string) => ({ blocks: [{ kind: "heading", text }] });

  it("fetches the content for the opened session and renders it over the stub", async () => {
    fetchPaneMock.mockResolvedValue(content("Rendered"));
    render(<PluginPaneBody entry={stub()} />);
    expect(await screen.findByText("Rendered")).toBeTruthy();
    expect(fetchPaneMock).toHaveBeenCalledWith("acme.kit", "p", "s1", expect.any(AbortSignal));
  });

  it("refetches when the session's UI revision moves and keeps the old content meanwhile", async () => {
    fetchPaneMock.mockResolvedValueOnce(content("First"));
    const entry = stub();
    const { rerender } = render(<PluginPaneBody entry={entry} />);
    expect(await screen.findByText("First")).toBeTruthy();

    fetchPaneMock.mockResolvedValueOnce(null);
    revisionRef.current = 1;
    rerender(<PluginPaneBody entry={entry} />);
    await waitFor(() => expect(fetchPaneMock).toHaveBeenCalledTimes(2));
    expect(screen.getByText("First")).toBeTruthy();

    fetchPaneMock.mockResolvedValueOnce(content("Second"));
    revisionRef.current = 2;
    rerender(<PluginPaneBody entry={entry} />);
    expect(await screen.findByText("Second")).toBeTruthy();
  });

  it("says so when a pane that never loaded cannot be rendered", async () => {
    render(<PluginPaneBody entry={stub()} />);
    expect(await screen.findByTestId("plugin-pane-failed")).toBeTruthy();
  });

  it("never fetches for an eager pane", () => {
    renderPane({ title: "Eager" });
    expect(fetchPaneMock).not.toHaveBeenCalled();
  });

  it("shows rendered simple-body content over a stub that carries blocks", async () => {
    fetchPaneMock.mockResolvedValue({ body: "Loaded content" });
    const withBlocks = (blocks: unknown[]): PluginUiEntry => ({
      ...pane({ title: "Stub title", blocks, footer: { text: "stub footer" } }),
      lazy: true,
    });
    const { unmount } = render(<PluginPaneBody entry={withBlocks([])} />);
    expect(await screen.findByText("Loaded content")).toBeTruthy();
    expect(screen.queryByText("stub footer")).toBeNull();
    unmount();

    render(<PluginPaneBody entry={withBlocks([{ kind: "heading", text: "Placeholder" }])} />);
    expect(await screen.findByText("Loaded content")).toBeTruthy();
    expect(screen.queryByText("Placeholder")).toBeNull();
  });

  it("reports an initial failure whatever blocks the stub carries", async () => {
    for (const blocks of [[], [{ kind: "heading", text: "Placeholder" }]]) {
      const { unmount } = render(<PluginPaneBody entry={{ ...pane({ blocks }), lazy: true }} />);
      expect(await screen.findByTestId("plugin-pane-failed")).toBeTruthy();
      expect(screen.queryByText("Placeholder")).toBeNull();
      unmount();
    }
  });

  it("shows a render that finishes after the revision moved, then refreshes once", async () => {
    let finishFirst: (payload: Record<string, unknown>) => void = () => {};
    let firstSignal: AbortSignal | undefined;
    fetchPaneMock.mockImplementationOnce(
      (_plugin: string, _pane: string, _session: string, signal: AbortSignal) =>
        new Promise((resolve) => {
          firstSignal = signal;
          finishFirst = resolve;
        }),
    );
    const entry = stub();
    const { rerender } = render(<PluginPaneBody entry={entry} />);
    await waitFor(() => expect(fetchPaneMock).toHaveBeenCalledTimes(1));

    for (const revision of [1, 2, 3]) {
      revisionRef.current = revision;
      rerender(<PluginPaneBody entry={entry} />);
    }
    expect(firstSignal?.aborted).toBe(false);
    expect(fetchPaneMock).toHaveBeenCalledTimes(1);

    fetchPaneMock.mockResolvedValueOnce(content("Newer"));
    await act(async () => finishFirst(content("Older")));
    expect(await screen.findByText("Newer")).toBeTruthy();
    expect(fetchPaneMock).toHaveBeenCalledTimes(2);
  });

  it("drops content of a previous runtime when the UI generation changes", async () => {
    fetchPaneMock.mockResolvedValueOnce(content("Old runtime"));
    const entry = stub();
    const { rerender } = render(<PluginPaneBody entry={entry} />);
    expect(await screen.findByText("Old runtime")).toBeTruthy();

    generationRef.current = 1;
    fetchPaneMock.mockResolvedValueOnce(null);
    rerender(<PluginPaneBody entry={entry} />);
    expect(await screen.findByTestId("plugin-pane-failed")).toBeTruthy();
    expect(screen.queryByText("Old runtime")).toBeNull();
    expect(fetchPaneMock).toHaveBeenCalledTimes(2);
  });

  describe("switching sessions", () => {
    const pending = new Map<string, (payload: Record<string, unknown>) => void>();
    const signals = new Map<string, AbortSignal>();
    const forSession = (session_id: string): PluginUiEntry => ({ ...stub(), session_id });

    beforeEach(() => {
      pending.clear();
      signals.clear();
      fetchPaneMock.mockImplementation(
        (_plugin: string, _pane: string, session: string, signal: AbortSignal) =>
          new Promise((resolve) => {
            pending.set(session, resolve);
            signals.set(session, signal);
          }),
      );
    });

    it("clears the content of the previous session before the new one answers", async () => {
      const { rerender } = render(<PluginPaneBody entry={forSession("s1")} />);
      await waitFor(() => expect(pending.has("s1")).toBe(true));
      await act(async () => pending.get("s1")?.(content("Session one")));
      expect(await screen.findByText("Session one")).toBeTruthy();

      rerender(<PluginPaneBody entry={forSession("s2")} />);
      await waitFor(() => expect(pending.has("s2")).toBe(true));
      expect(screen.queryByText("Session one")).toBeNull();
      await act(async () => pending.get("s2")?.(content("Session two")));
      expect(await screen.findByText("Session two")).toBeTruthy();
    });

    it("never lets a request still pending across the switch show its late result", async () => {
      const { rerender } = render(<PluginPaneBody entry={forSession("s1")} />);
      await waitFor(() => expect(pending.has("s1")).toBe(true));

      rerender(<PluginPaneBody entry={forSession("s2")} />);
      await waitFor(() => expect(pending.has("s2")).toBe(true));
      expect(signals.get("s1")?.aborted).toBe(true);

      await act(async () => pending.get("s1")?.(content("Late session one")));
      expect(screen.queryByText("Late session one")).toBeNull();
      await act(async () => pending.get("s2")?.(content("Session two")));
      expect(await screen.findByText("Session two")).toBeTruthy();
      expect(screen.queryByText("Late session one")).toBeNull();
    });
  });

  describe("recovery", () => {
    beforeEach(() => vi.useFakeTimers());
    afterEach(() => vi.useRealTimers());

    it("retries a failed render a bounded number of times", async () => {
      fetchPaneMock.mockResolvedValueOnce(null).mockResolvedValueOnce(content("Recovered"));
      render(<PluginPaneBody entry={stub()} />);
      await act(async () => vi.advanceTimersByTimeAsync(0));
      expect(screen.getByTestId("plugin-pane-failed")).toBeTruthy();

      await act(async () => vi.advanceTimersByTimeAsync(2_000));
      expect(screen.getByText("Recovered")).toBeTruthy();
      expect(fetchPaneMock).toHaveBeenCalledTimes(2);
    });

    it("stops retrying once the attempts are spent", async () => {
      render(<PluginPaneBody entry={stub()} />);
      await act(async () => vi.advanceTimersByTimeAsync(120_000));
      expect(fetchPaneMock).toHaveBeenCalledTimes(4);
      expect(screen.getByTestId("plugin-pane-failed")).toBeTruthy();
    });
  });
});
