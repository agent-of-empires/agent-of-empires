// @vitest-environment jsdom

import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { MemoryRouter } from "react-router-dom";
import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from "vitest";
import type { PluginUiEntry } from "../../../lib/api";
import { PluginPaneBody, SessionPluginPaneBody } from "../PluginPane";
import {
  PluginComposerActionRows,
  PluginComposerActions,
  PluginComposerStatus,
  PluginHeaderStartSegments,
  PluginHomePanes,
  PluginRowBadges,
  PluginRowColumn,
} from "../PluginSlots";
import { TopBarPluginStrip } from "../TopBarPluginStrip";
import { composerDraftOperation } from "../composerDraftOperation";

const { entriesRef, revisionRef, pokeMock, invokeMock, fetchPaneMock } = vi.hoisted(() => ({
  entriesRef: { current: [] as PluginUiEntry[] },
  revisionRef: { current: 0 },
  pokeMock: vi.fn(),
  fetchPaneMock: vi.fn(async (): Promise<Record<string, unknown> | null> => null),
  invokeMock: vi.fn(async (): Promise<{ baselineRevision: number | null } | null> => ({ baselineRevision: 0 })),
}));
vi.mock("../../../lib/pluginUiContext", () => ({
  usePluginUiEntries: () => entriesRef.current,
  usePluginUiRefreshing: () => false,
  usePluginUiRevision: () => revisionRef.current,
  usePluginUiGeneration: () => 0,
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
const action = (id: number) => ({ kind: "action", label: `Merge ${id}`, method: "demo.merge", params: { id } });
const section = (title: string, ...children: object[]) => ({ kind: "section", collapsible: true, title, children });
const renderStatusBar = () =>
  render(
    <MemoryRouter>
      <TopBarPluginStrip floating={false} />
    </MemoryRouter>,
  );
const spinner = (c: HTMLElement) => c.querySelector("svg.animate-spin");

beforeEach(() => {
  entriesRef.current = [];
  revisionRef.current = 0;
  pokeMock.mockClear();
  fetchPaneMock.mockReset();
  fetchPaneMock.mockResolvedValue(null);
  invokeMock.mockReset();
  invokeMock.mockImplementation(async () => ({ baselineRevision: 0 }));
});

describe("plugin slots", () => {
  it("resolves a docked pane's current full payload without crossing Session scope", () => {
    entriesRef.current = [pane({ body: "First body" }), { ...pane({ body: "Other Session" }), session_id: "s2" }];
    const body = (sessionId: string) => <SessionPluginPaneBody paneId="plugin:acme.kit:p" sessionId={sessionId} />;
    const view = render(body("s1"));
    expect(view.getByText("First body")).toBeTruthy();
    entriesRef.current = [pane({ body: "Fresh body" }), { ...pane({ body: "Other Session" }), session_id: "s2" }];
    view.rerender(body("s1"));
    expect(view.getByText("Fresh body")).toBeTruthy();
    expect(view.queryByText("First body")).toBeNull();
    expect(view.queryByText("Other Session")).toBeNull();
    view.rerender(body("s2"));
    expect(view.getByText("Other Session")).toBeTruthy();
    view.rerender(body("gone"));
    expect(view.queryByTestId("plugin-pane-body")).toBeNull();
  });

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

  it("the phone + sheet's plugin group appears only when a plugin action exists", () => {
    const getSnapshot = () => ({ text: "hello", selectionStart: 1, selectionEnd: 5 });
    const { container, rerender } = render(<PluginComposerActionRows sessionId="s1" getSnapshot={getSnapshot} />);
    expect(container.firstChild).toBeNull();
    entriesRef.current = [
      {
        plugin_id: "acme.voice",
        slot: "composer-action",
        id: "dictate",
        session_id: "s1",
        payload: { label: "Voice", method: "voice.start", icon: "mic" },
      },
    ];
    rerender(<PluginComposerActionRows sessionId="s1" getSnapshot={getSnapshot} />);
    expect(screen.getByRole("group", { name: "From plugins" })).toBeTruthy();
    expect(screen.getByText("From plugins")).toBeTruthy();
    expect(screen.getByTestId("plugin-composer-action").textContent).toContain("Voice");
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

  it.each<[string, Record<string, unknown>[], "Merge" | "pane"]>([
    ["its place and text change", [{ ...action(13) }, { ...action(12), label: "Merge now" }], "Merge"],
    ["it moves to another section", [section("Ready", action(12)), section("Rest", action(13))], "Merge"],
    ["one of two equal ones goes", [action(12)], "Merge"],
    ["it moves and has a twin", [section("Ready", action(12), action(12))], "pane"],
  ])("a refresh keeps the focus on the action, never on another one, when %s", (_, after, expected) => {
    const entry = (blocks: Record<string, unknown>[]) => <PluginPaneBody entry={pane({ blocks })} />;
    const { rerender } = render(entry([action(12), action(12), action(13)]));
    screen.getAllByText("Merge 12")[1]!.focus();
    rerender(entry(after));
    const focused = document.activeElement as HTMLElement;
    if (expected === "pane") expect(focused.getAttribute("tabindex")).toBe("-1");
    else expect(focused.dataset.paneAction).toContain('"id":12');
  });

  it.each([
    ["its address changes", [1]],
    ["its row goes and one with the same action stays", [1, 2]],
  ])("a row's focused link does not become another link when %s", (_, before) => {
    const row = (pr: number) => ({ ...action(12), kind: "row", href: `https://example.com/${pr}` });
    const { rerender } = renderBlocks(...before.map(row));
    screen.getAllByRole("link")[0]!.focus();
    rerender(<PluginPaneBody entry={pane({ blocks: [row(2)] })} />);
    expect(document.activeElement!.getAttribute("tabindex")).toBe("-1");
  });

  it.each([
    ["a row's link", { kind: "row", href: "https://example.com/1" }, { kind: "row", href: "https://example.com/2" }],
    ["an action's link", { href: "https://example.com/1" }, { href: "https://example.com/2" }],
    ["the way to say no params", { params: undefined }, { params: {} }],
    ["null for no params", { params: null }, { params: {} }],
    ["what the Daemon overwrites", { params: { id: 12, session_id: "s1", origin: "x" } }, { params: { id: 12 } }],
    ["the order of the params", { params: { id: 12, at: { x: 1, y: 2 } } }, { params: { at: { y: 2, x: 1 }, id: 12 } }],
  ])("a refresh that changes only %s while the action is sent does not let it be sent twice", (_, before, after) => {
    invokeMock.mockReturnValue(new Promise(() => {}));
    const { rerender } = renderBlocks({ ...action(12), ...before });
    fireEvent.click(screen.getByRole("button"));
    rerender(<PluginPaneBody entry={pane({ blocks: [{ ...action(12), ...after }] })} />);
    const button = screen.getByRole<HTMLButtonElement>("button");
    expect(button.disabled).toBe(true);
    fireEvent.click(button);
    expect(invokeMock).toHaveBeenCalledTimes(1);
  });

  it("an action stays busy in its own session while another one is shown", async () => {
    let answer!: (accepted: { baselineRevision: number }) => void;
    invokeMock.mockReturnValue(new Promise((resolve) => (answer = resolve)));
    const show = (session_id: string) => <PluginPaneBody entry={{ ...pane({ blocks: [action(12)] }), session_id }} />;
    const { rerender } = render(show("s1"));
    const isDisabled = () => screen.getByRole<HTMLButtonElement>("button").disabled;
    fireEvent.click(screen.getByRole("button"));

    rerender(show("s2"));
    expect(isDisabled()).toBe(false);
    rerender(show("s1"));
    expect(isDisabled()).toBe(true);

    // The answer arrives in the other session; the plugin has yet to push.
    rerender(show("s2"));
    await act(async () => answer({ baselineRevision: 0 }));
    rerender(show("s1"));
    expect(isDisabled()).toBe(true);
    revisionRef.current = 1;
    rerender(show("s1"));
    expect(isDisabled()).toBe(false);
  });

  it("an earlier press with the same baseline does not end a later one", async () => {
    vi.useFakeTimers();
    try {
      // The Daemon is one revision ahead of the page, so the first press does not hold the button yet.
      invokeMock.mockResolvedValue({ baselineRevision: 1 });
      const entry = pane({ blocks: [action(12)] });
      const { rerender } = render(<PluginPaneBody entry={entry} />);
      const button = screen.getByRole<HTMLButtonElement>("button");
      const press = () => act(async () => void fireEvent.click(button));
      const wait = (ms: number) => act(() => vi.advanceTimersByTimeAsync(ms));
      await press();
      await wait(5000);
      await press();
      expect(invokeMock).toHaveBeenCalledTimes(2);
      revisionRef.current = 1;
      rerender(<PluginPaneBody entry={entry} />);

      await wait(10_000);
      expect(button.disabled).toBe(true);
      await wait(5000);
      expect(button.disabled).toBe(false);
    } finally {
      vi.useRealTimers();
    }
  });

  it("a refresh keeps a folded section folded when a block above it goes and its title changes", () => {
    const { container, rerender } = renderBlocks(action(12), section("Checks (2)", REFRESH));
    const fold = container.querySelector("details")!;
    fold.open = false;
    rerender(<PluginPaneBody entry={pane({ blocks: [section("Checks (1)", REFRESH)] })} />);
    expect(container.querySelector("details")).toBe(fold);
    expect(fold.open).toBe(false);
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

  describe("markdown block", () => {
    // Preload the lazy renderer so the first case does not race a cold import against findBy's timeout.
    beforeAll(() => import("../BlockMarkdown"));
    // The markdown renderer is a lazy chunk, so wait for it to mount.
    const md = async (text: string, extra: Record<string, unknown> = {}) => {
      const result = renderBlocks({ kind: "markdown", text, ...extra });
      await screen.findByTestId("plugin-pane-markdown");
      return result;
    };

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

    it("renders a markdown image as its alt text, never loading the URL", async () => {
      const { container } = await md("![the logo](https://evil.test/p.png)");
      expect(container.querySelector("img")).toBeNull();
      expect(screen.getByText("the logo")).toBeTruthy();
    });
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

    it("stops retrying once the attempts are spent", async () => {
      render(<PluginPaneBody entry={stub()} />);
      await act(async () => vi.advanceTimersByTimeAsync(120_000));
      expect(fetchPaneMock).toHaveBeenCalledTimes(4);
      expect(screen.getByTestId("plugin-pane-failed")).toBeTruthy();
    });
  });
});
