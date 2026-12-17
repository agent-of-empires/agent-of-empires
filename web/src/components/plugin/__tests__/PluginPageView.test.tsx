// @vitest-environment jsdom

import { act, fireEvent, render, renderHook, screen, waitFor, within } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { PluginPage } from "../../../lib/api";
import type { ResolvedTheme } from "../../../lib/theme";
import { setResolvedTheme } from "../../../lib/theme";
import { setHeaderPageSlot } from "../../../lib/headerSlot";
import { useState, type ReactNode } from "react";
import { MemoryRouter } from "react-router-dom";
import { PluginPageView } from "../PluginPageView";
import { TopBar } from "../../TopBar";
import { feedDrawerSwipe, useDrawerSwipe } from "../../../hooks/useDrawerSwipe";
import { mayHaveSoftKeyboard } from "../../../lib/editingFocus";
import { useSplitPaneSession } from "../../../lib/splitPaneSession";
import type { SessionMenuRequest } from "../PluginSessionMenu";

const h = vi.hoisted(() => ({
  wide: true,
  roomForBeside: true,
  pages: null as PluginPage[] | null,
  mint: vi.fn<(url: string) => Promise<boolean>>(),
  sessions: vi.fn(),
  uiState: vi.fn(),
  action: vi.fn(),
  worker: vi.fn(),
  archive: vi.fn(),
  trash: vi.fn(),
  openSession: vi.fn(),
  openTab: vi.fn(),
  renderSession: vi.fn<(id: string) => { title: string; view: ReactNode } | null>(),
  renderSessionMenu: vi.fn<(request: SessionMenuRequest) => ReactNode>(),
}));
vi.mock("../../../hooks/useIsWideViewport", () => ({ useIsWideViewport: () => h.wide }));
vi.mock("../../../hooks/useMediaQuery", () => ({ useMediaQuery: () => h.roomForBeside }));
vi.mock("../../../lib/sessionRoute", () => ({
  requestOpenSession: (id: string, path?: string) => h.openSession(id, path),
  openSessionTab: (id: string) => h.openTab(id),
}));
vi.mock("../../../lib/pluginUiContext", async (importActual) => ({
  ...(await importActual<typeof import("../../../lib/pluginUiContext")>()),
  usePluginPages: () => h.pages,
}));
vi.mock("../../../lib/api", () => ({
  mintPluginPageTicket: (url: string) => h.mint(url),
  fetchPluginSessions: (pluginId: string) => h.sessions(pluginId),
  fetchPluginUiState: () => h.uiState(),
  invokePluginAction: (...args: unknown[]) => h.action(...args),
  callPluginWorker: (...args: unknown[]) => h.worker(...args),
  setSessionArchive: (...args: unknown[]) => h.archive(...args),
  trashSession: (...args: unknown[]) => h.trash(...args),
}));

const board: PluginPage = {
  plugin_id: "acme.kit",
  id: "board",
  title: "Board",
  icon: null,
  url: "/api/plugins/acme.kit/pages/board",
  capabilities: ["session.read"],
  split_view: true,
};

/** The dashboard's side: it keeps the split pane's selection, as App does in `?session=`. */
function Host({
  readOnly = false,
  link = null,
  onBack = () => {},
  initial = null,
}: {
  readOnly?: boolean;
  link?: string | null;
  onBack?: () => void;
  initial?: string | null;
}) {
  const [selected, setSelected] = useState<string | null>(initial);
  return (
    <PluginPageView
      pluginId="acme.kit"
      pageId="board"
      onBack={onBack}
      readOnly={readOnly}
      cityhall={false}
      theme={null}
      link={link}
      selectedSessionId={selected}
      onSelectSession={setSelected}
      renderSession={() => h.renderSession(selected!)}
      renderSessionMenu={h.renderSessionMenu}
    />
  );
}

const view = () => render(<Host />);

/** An open channel's `openSession` call, as a page's click sends it. */
const openSession = (id: string, params = {}) => ({
  aoeBridge: 1,
  id: "open",
  method: "openSession",
  params: { id, ...params },
});

const darkTheme = {
  name: "night",
  source: "builtin",
  appearance: "dark",
  web: { cssVars: { "--color-surface-900": "#000" } },
  terminal: { cssVars: { "--term-bg": "#111" } },
  syntax: { shikiTheme: "x" },
} as const satisfies ResolvedTheme;

function fakePort() {
  const port = { postMessage: vi.fn(), close: vi.fn(), onmessage: null as ((e: { data: unknown }) => void) | null };
  const request = (data: unknown) => act(() => port.onmessage?.({ data }));
  return { port, request };
}

async function openFrame(ui: ReactNode = <Host />) {
  h.mint.mockResolvedValue(true);
  const utils = render(ui);
  const frame = (await screen.findByTestId("plugin-page-frame")) as HTMLIFrameElement;
  const win = frame.contentWindow!;
  // jsdom's MessageEvent rejects foreign ports, so attach the transferred port after construction.
  const send = (data: unknown, ports: unknown[] = [], source: Window | null = win) =>
    act(() => {
      const event = new MessageEvent("message", { data, source, origin: "null" });
      Object.defineProperty(event, "ports", { value: ports });
      window.dispatchEvent(event);
    });
  const nonce = new URL(frame.src).hash.slice(1);
  return { ...utils, frame, send, nonce };
}

beforeEach(() => {
  h.pages = [board];
  h.mint.mockReset();
  h.sessions.mockReset();
  h.uiState.mockReset();
  h.action.mockReset();
  h.worker.mockReset();
  h.archive.mockReset();
  h.trash.mockReset();
  h.openSession.mockReset();
  h.openTab.mockReset();
  h.wide = true;
  h.roomForBeside = true;
  h.renderSession.mockReset().mockImplementation((id) => ({ title: `Title ${id}`, view: <p>session {id}</p> }));
  h.renderSessionMenu.mockReset().mockReturnValue(null);
  localStorage.clear();
  // A wide screen's app header, whose middle the page fills.
  headerSlot = document.createElement("div");
  document.body.appendChild(headerSlot);
  setHeaderPageSlot(headerSlot);
});

afterEach(() => {
  act(() => setHeaderPageSlot(null));
  headerSlot.remove();
});

let headerSlot: HTMLElement;

async function readyFrame(ui?: ReactNode) {
  const opened = await openFrame(ui);
  const channel = fakePort();
  await opened.send({ aoeBridge: 1, id: "r", method: "ready", params: { nonce: opened.nonce } }, [channel.port]);
  return { ...opened, ...channel };
}

const pushes = (port: ReturnType<typeof fakePort>["port"], event: string) =>
  port.postMessage.mock.calls
    .map(([m]) => m)
    .filter((m) => m.event === event)
    .map((m) => m.data);

describe("PluginPageView", () => {
  it("frames the page, sandboxed to scripts only, once its ticket is minted", async () => {
    let resolve!: (ok: boolean) => void;
    h.mint.mockReturnValue(new Promise((r) => (resolve = r)));
    view();
    expect(h.mint).toHaveBeenCalledWith(board.url);
    expect(screen.queryByTestId("plugin-page-frame")).toBeNull();
    resolve(true);
    const frame = await screen.findByTestId("plugin-page-frame");
    expect(frame.getAttribute("sandbox")).toBe("allow-scripts allow-downloads");
    expect(frame.getAttribute("referrerpolicy")).toBe("no-referrer");
    expect(frame.getAttribute("src")).toMatch(new RegExp(`^${board.url}#[0-9a-f]{32}$`));
  });

  it.each([
    { name: "a page no active plugin declares", pages: [], mintOk: true, text: "Page not found" },
    { name: "a failed ticket mint", pages: [board], mintOk: false, text: "This page could not be opened" },
  ])("shows an empty state for $name", async ({ pages, mintOk, text }) => {
    h.pages = pages;
    h.mint.mockResolvedValue(mintOk);
    view();
    expect(await screen.findByText(text)).toBeTruthy();
    expect(screen.queryByTestId("plugin-page-frame")).toBeNull();
  });

  it("on a wide screen a header page draws nothing of its own, and the page has its full size", async () => {
    await openFrame();
    expect(screen.queryByTestId("plugin-page-header")).toBeNull();
    expect(screen.queryByRole("button", { name: "Back" })).toBeNull();
    expect(headerSlot.childElementCount).toBe(0);
    expect(screen.queryByTestId("plugin-page-split-session")).toBeNull();
    expect(screen.queryByTestId("plugin-page-split-resize")).toBeNull();
    const root = screen.getByTestId("plugin-page-view");
    expect(root.childElementCount).toBe(1);
    expect(root.firstElementChild!.contains(screen.getByTestId("plugin-page-frame"))).toBe(true);
  });

  it("on a wide screen a sidebar page puts only its title in the header slot", async () => {
    h.pages = [{ ...board, placement: "sidebar" }];
    await openFrame();
    expect(screen.queryByRole("button", { name: "Back" })).toBeNull();
    expect(screen.queryByTestId("plugin-page-header")).toBeNull();
    expect(headerSlot.textContent).toBe("Board");
    expect(headerSlot.querySelector("button")).toBeNull();
  });

  it("on a phone a sidebar page draws no back button; the shell heading carries the title", async () => {
    act(() => setHeaderPageSlot(null));
    h.wide = false;
    h.pages = [{ ...board, placement: "sidebar" }];
    h.mint.mockResolvedValue(true);
    render(
      <MemoryRouter>
        <TopBar
          activeWorkspace={undefined}
          activeSession={null}
          onToggleSidebar={() => {}}
          onOpenPalette={() => {}}
          needsYouCount={0}
          isDevBuild={false}
          appMenu={[]}
          onGoDashboard={() => {}}
          sidebarColumnVisible={false}
          rightColumnVisible={false}
          phoneFloating
          phonePageTitle={board.title}
        />
        <Host />
      </MemoryRouter>,
    );
    await screen.findByTestId("plugin-page-frame");
    expect(screen.queryByRole("button", { name: "Back" })).toBeNull();
    const heading = screen.getByRole("heading", { level: 1, name: "Board" });
    expect(heading.className).toContain("float-control");
    expect(heading.className).toContain("group-has-[[data-live-slow-notice]]/center:hidden");
    expect(screen.queryByRole("button", { name: "Board" })).toBeNull();
  });

  it("on a phone heads the page with a back button and its title", async () => {
    act(() => setHeaderPageSlot(null));
    h.wide = false;
    const onBack = vi.fn();
    h.mint.mockResolvedValue(true);
    render(<Host onBack={onBack} />);
    await screen.findByTestId("plugin-page-frame");
    expect(screen.getByRole("heading", { level: 1 }).textContent).toBe("Board");
    fireEvent.click(screen.getByRole("button", { name: "Back" }));
    expect(onBack).toHaveBeenCalledTimes(1);
  });

  it("waits for the first poll instead of reporting a deep-linked page missing", () => {
    h.pages = null;
    view();
    expect(screen.queryByTestId("plugin-page-empty")).toBeNull();
    expect(screen.queryByRole("button", { name: "Back" })).toBeNull();
    expect(screen.queryByRole("heading")).toBeNull();
    expect(h.mint).not.toHaveBeenCalled();
  });

  it("hands the channel only to its own frame's ready, then serves requests over it", async () => {
    h.sessions.mockResolvedValue({ sessions: [{ id: "s" }] });
    const { send, nonce } = await openFrame();
    const foreign = fakePort();
    await send({ aoeBridge: 1, id: 1, method: "ready", params: { nonce } }, [foreign.port], window);
    await send({ aoeBridge: 1, id: 2, method: "sessions.list" }, [foreign.port]);
    expect(foreign.port.onmessage).toBeNull();

    const { port, request } = fakePort();
    await send({ aoeBridge: 1, id: "r", method: "ready", params: { nonce } }, [port]);
    expect(port.postMessage).toHaveBeenCalledWith({ aoeBridge: 1, id: "r", result: null });
    const late = fakePort();
    await send({ aoeBridge: 1, id: "r2", method: "ready", params: { nonce } }, [late.port]);
    expect(late.port.onmessage).toBeNull();

    await request({ aoeBridge: 1, id: 3, method: "sessions.list" });
    await waitFor(() => expect(port.postMessage).toHaveBeenCalledWith({ aoeBridge: 1, id: 3, result: [{ id: "s" }] }));
    expect(h.sessions.mock.calls).toEqual([["acme.kit"]]);
  });

  it("keeps `hidden` on its own plugin's pages in plugins.uiState and off every other plugin's", async () => {
    const listed = (plugin_id: string, id: string, hidden: boolean) => ({ ...board, plugin_id, id, hidden });
    const entries = [{ plugin_id: "other.kit", slot: "status-bar", id: "e", payload: { text: "hi" } }];
    h.uiState.mockResolvedValue({
      entries,
      notifications: [],
      pages: [listed("acme.kit", "board", true), listed("other.kit", "on", false), listed("other.kit", "off", true)],
    });
    const { port, request } = await readyFrame();
    await request({ aoeBridge: 1, id: 3, method: "plugins.uiState" });
    const other = { ...board, plugin_id: "other.kit" };
    await waitFor(() =>
      expect(port.postMessage.mock.lastCall![0]).toStrictEqual({
        aoeBridge: 1,
        id: 3,
        result: {
          entries,
          notifications: [],
          pages: [listed("acme.kit", "board", true), { ...other, id: "on" }, { ...other, id: "off" }],
        },
      }),
    );
  });

  const workerRequest = (id: number, params: object) => ({ aoeBridge: 1, id, method: "request", params });
  const replyTo = (port: ReturnType<typeof fakePort>["port"], id: number) =>
    port.postMessage.mock.calls.map(([m]) => m).find((m) => m.id === id);

  it("answers a request with its own plugin's worker reply, or with the reason it failed", async () => {
    const { port, request } = await readyFrame();
    h.worker.mockResolvedValueOnce({ ok: true, result: { data: "AA==" } });
    await request(workerRequest(1, { name: "picture", params: { id: 7 }, pluginId: "other.kit" }));
    await waitFor(() => expect(replyTo(port, 1)).toEqual({ aoeBridge: 1, id: 1, result: { data: "AA==" } }));
    expect(h.worker.mock.calls).toEqual([["acme.kit", "picture", { id: 7 }]]);

    h.worker.mockResolvedValueOnce({ ok: false, message: "timed out" });
    await request(workerRequest(2, { name: "picture" }));
    await waitFor(() =>
      expect(replyTo(port, 2)).toEqual({
        aoeBridge: 1,
        id: 2,
        error: { code: "failed", message: "timed out" },
      }),
    );
  });

  it("runs at most four worker requests at a time, also across a poll, and frees a place however one ends", async () => {
    const { port, request, rerender } = await readyFrame();
    const settle: ((reply: object) => void)[] = [];
    h.worker.mockImplementation(() => new Promise((resolve) => settle.push(resolve)));
    for (const id of [1, 2, 3, 4]) await request(workerRequest(id, { name: "picture" }));
    h.pages = [{ ...board, title: "Renamed" }];
    rerender(<Host />);
    await request(workerRequest(5, { name: "picture" }));
    await waitFor(() => expect(replyTo(port, 5)).toMatchObject({ error: { code: "busy" } }));
    expect(h.worker).toHaveBeenCalledTimes(4);

    settle[0]!({ ok: true, result: null });
    settle[1]!({ ok: false });
    await waitFor(() => expect(replyTo(port, 1)).toEqual({ aoeBridge: 1, id: 1, result: null }));
    await waitFor(() => expect(replyTo(port, 2)).toMatchObject({ error: { code: "failed" } }));
    for (const id of [6, 7, 8]) await request(workerRequest(id, { name: "picture" }));
    await waitFor(() => expect(replyTo(port, 8)).toMatchObject({ error: { code: "busy" } }));
    expect(h.worker).toHaveBeenCalledTimes(6);
  });

  it("hands the channel only to a ready that echoes this opening's nonce", async () => {
    const { send, nonce } = await openFrame();
    for (const params of [undefined, { nonce: "" }, { nonce: "0".repeat(32) }]) {
      const guess = fakePort();
      await send({ aoeBridge: 1, id: "g", method: "ready", params }, [guess.port]);
      expect(guess.port.onmessage).toBeNull();
    }
    const { port } = fakePort();
    await send({ aoeBridge: 1, id: "r", method: "ready", params: { nonce } }, [port]);
    expect(port.onmessage).not.toBeNull();
  });

  it("hands the URL's link only to a deep_link page and only when the value is safe", async () => {
    const open = async (link: string | null) => {
      const utils = render(<Host link={link} />);
      const frame = (await screen.findByTestId("plugin-page-frame")) as HTMLIFrameElement;
      const { port } = fakePort();
      const event = new MessageEvent("message", {
        data: { aoeBridge: 1, id: "r", method: "ready", params: { nonce: new URL(frame.src).hash.slice(1) } },
        source: frame.contentWindow,
        origin: "null",
      });
      Object.defineProperty(event, "ports", { value: [port] });
      act(() => window.dispatchEvent(event));
      return { ...utils, frame, port };
    };
    h.mint.mockResolvedValue(true);
    const cases = [
      { deepLink: true, link: "ab12-CD_3.~", want: "ab12-CD_3.~" },
      { deepLink: true, link: "a b", want: null },
      { deepLink: true, link: "a/../b", want: null },
      { deepLink: true, link: "a".repeat(129), want: null },
      { deepLink: false, link: "ab12", want: null },
    ];
    for (const { deepLink, link, want } of cases) {
      h.pages = [{ ...board, deep_link: deepLink }];
      const { port, frame, unmount } = await open(link);
      expect(pushes(port, "context")[0].link, `${deepLink} ${link}`).toBe(want);
      expect(frame.src).not.toContain("link");
      unmount();
    }
  });

  it("pushes a changed link to an open page without reloading it", async () => {
    h.pages = [{ ...board, deep_link: true }];
    h.mint.mockResolvedValue(true);
    const { rerender } = render(<Host link="one" />);
    const frame = (await screen.findByTestId("plugin-page-frame")) as HTMLIFrameElement;
    const { port } = fakePort();
    const event = new MessageEvent("message", {
      data: { aoeBridge: 1, id: "r", method: "ready", params: { nonce: new URL(frame.src).hash.slice(1) } },
      source: frame.contentWindow,
      origin: "null",
    });
    Object.defineProperty(event, "ports", { value: [port] });
    act(() => window.dispatchEvent(event));
    expect(pushes(port, "context")[0].link).toBe("one");

    rerender(<Host link="two" />);
    rerender(<Host link={null} />);
    expect(pushes(port, "link")).toEqual([{ link: "two" }, { link: null }]);
    expect(screen.getByTestId("plugin-page-frame")).toBe(frame);
  });

  it("pushes context again when the modes change on an open page, with its current link", async () => {
    h.pages = [{ ...board, deep_link: true }];
    h.mint.mockResolvedValue(true);
    // Opened before /api/about answered, so the page starts read-only.
    const { rerender } = render(<Host readOnly link="one" />);
    const frame = (await screen.findByTestId("plugin-page-frame")) as HTMLIFrameElement;
    const { port } = fakePort();
    const event = new MessageEvent("message", {
      data: { aoeBridge: 1, id: "r", method: "ready", params: { nonce: new URL(frame.src).hash.slice(1) } },
      source: frame.contentWindow,
      origin: "null",
    });
    Object.defineProperty(event, "ports", { value: [port] });
    act(() => window.dispatchEvent(event));
    rerender(<Host readOnly link="two" />);
    rerender(<Host readOnly={false} link="two" />);
    // The same modes again: nothing new to tell the page.
    rerender(<Host readOnly={false} link="two" />);
    expect(pushes(port, "context").map((c) => [c.readOnly, c.link])).toEqual([
      [true, "one"],
      [false, "two"],
    ]);
    expect(screen.getByTestId("plugin-page-frame")).toBe(frame);
  });

  it("pushes context and theme after ready, and every later theme change", async () => {
    const { send, nonce } = await openFrame();
    const { port } = fakePort();
    await send({ aoeBridge: 1, id: "r", method: "ready", params: { nonce } }, [port]);
    expect(port.postMessage).toHaveBeenCalledWith({
      aoeBridge: 1,
      event: "context",
      data: {
        readOnly: false,
        cityhall: false,
        pluginId: "acme.kit",
        pageId: "board",
        bridgeVersion: 1,
        link: null,
        inputBridge: true,
        headerTabs: true,
        inlineMedia: true,
        workerRequests: true,
      },
    });
    act(() => setResolvedTheme(darkTheme));
    expect(port.postMessage).toHaveBeenLastCalledWith({
      aoeBridge: 1,
      event: "theme",
      data: { appearance: "dark", cssVars: { "--color-surface-900": "#000", "--term-bg": "#111" } },
    });
  });

  it("tears the frame down and closes the channel when it loads a second document, then reopens fresh", async () => {
    const { frame, send, nonce } = await openFrame();
    const { port } = fakePort();
    fireEvent.load(frame);
    await send({ aoeBridge: 1, id: "r", method: "ready", params: { nonce } }, [port]);
    expect(screen.getByTestId("plugin-page-frame")).toBe(frame);
    fireEvent.load(frame);
    expect(port.close).toHaveBeenCalled();
    expect(screen.queryByTestId("plugin-page-frame")).toBeNull();
    fireEvent.click(screen.getByText("Reopen"));
    expect(h.mint).toHaveBeenCalledTimes(2);
    const reopened = await screen.findByTestId("plugin-page-frame");
    expect(reopened).not.toBe(frame);
    // A fresh frame's first load is not a reload.
    fireEvent.load(reopened);
    expect(screen.getByTestId("plugin-page-frame")).toBe(reopened);
  });

  it("keeps the frame invisible until its first load, and a reopened one until its own", async () => {
    const { frame } = await openFrame();
    expect(frame.classList).toContain("invisible");
    fireEvent.load(frame);
    expect(frame.classList).not.toContain("invisible");
    fireEvent.load(frame);
    fireEvent.click(screen.getByText("Reopen"));
    const reopened = await screen.findByTestId("plugin-page-frame");
    expect(reopened.classList).toContain("invisible");
    fireEvent.load(reopened);
    expect(reopened.classList).not.toContain("invisible");
  });

  it("gives up on a frame that never loads, and Retry opens a fresh hidden one", async () => {
    vi.useFakeTimers();
    try {
      h.mint.mockResolvedValue(true);
      view();
      // Resolves the mint and commits the frame with its effects.
      await act(async () => {});
      const frame = screen.getByTestId("plugin-page-frame");
      act(() => vi.advanceTimersByTime(14_999));
      expect(screen.getByTestId("plugin-page-frame")).toBe(frame);
      act(() => vi.advanceTimersByTime(1));
      expect(screen.queryByTestId("plugin-page-frame")).toBeNull();
      expect(screen.getByText("This page did not load")).toBeTruthy();
      fireEvent.click(screen.getByText("Retry"));
      await act(async () => {});
      expect(h.mint).toHaveBeenCalledTimes(2);
      const retried = screen.getByTestId("plugin-page-frame");
      expect(retried.classList).toContain("invisible");
      fireEvent.load(retried);
      act(() => vi.advanceTimersByTime(15_000));
      expect(screen.getByTestId("plugin-page-frame")).toBe(retried);
      expect(retried.classList).not.toContain("invisible");
    } finally {
      vi.useRealTimers();
    }
  });

  it("keeps the frame and its ticket when a poll replaces the page object", async () => {
    const { frame, rerender } = await openFrame();
    fireEvent.load(frame);
    h.pages = [{ ...board, title: "Renamed" }];
    rerender(<Host />);
    expect(screen.getByTestId("plugin-page-frame")).toBe(frame);
    expect(h.mint).toHaveBeenCalledTimes(1);
  });

  it("archives and trashes the target session, replying null or failed", async () => {
    h.pages = [{ ...board, capabilities: ["session.read", "session.write"] }];
    h.sessions.mockResolvedValue({ sessions: [{ id: "s" }] });
    h.archive.mockResolvedValue({ id: "s" });
    h.trash.mockResolvedValueOnce({ id: "s" }).mockResolvedValueOnce(null);
    const { send, nonce } = await openFrame();
    const { port, request } = fakePort();
    await send({ aoeBridge: 1, id: "r", method: "ready", params: { nonce } }, [port]);
    await request({ aoeBridge: 1, id: 2, method: "session.archive", params: { id: "s" } });
    await request({ aoeBridge: 1, id: 3, method: "session.trash", params: { id: "s" } });
    await waitFor(() => expect(port.postMessage).toHaveBeenCalledWith({ aoeBridge: 1, id: 3, result: null }));
    await request({ aoeBridge: 1, id: 4, method: "session.trash", params: { id: "s" } });
    await waitFor(() =>
      expect(port.postMessage).toHaveBeenCalledWith(
        expect.objectContaining({ id: 4, error: expect.objectContaining({ code: "failed" }) }),
      ),
    );
    expect(port.postMessage).toHaveBeenCalledWith({ aoeBridge: 1, id: 2, result: null });
    expect(h.archive.mock.calls).toEqual([["s", true]]);
    expect(h.trash.mock.calls).toEqual([["s"], ["s"]]);
  });

  it.each(["other", "../plugins/victim/uninstall#", "..", "%2e%2e", "s/../x"])(
    "refuses to archive or trash %s, which sessions.list does not return",
    async (id) => {
      h.pages = [{ ...board, capabilities: ["session.read", "session.write"] }];
      h.sessions.mockResolvedValue({ sessions: [{ id: "s" }] });
      const { send, nonce } = await openFrame();
      const { port, request } = fakePort();
      await send({ aoeBridge: 1, id: "r", method: "ready", params: { nonce } }, [port]);
      await request({ aoeBridge: 1, id: 2, method: "session.archive", params: { id } });
      await request({ aoeBridge: 1, id: 3, method: "session.trash", params: { id } });
      await waitFor(() => {
        for (const reqId of [2, 3]) {
          expect(port.postMessage).toHaveBeenCalledWith(
            expect.objectContaining({ id: reqId, error: expect.objectContaining({ code: "invalid_params" }) }),
          );
        }
      });
      expect(h.archive).not.toHaveBeenCalled();
      expect(h.trash).not.toHaveBeenCalled();
    },
  );

  it("gates an open channel's requests on the current mode", async () => {
    const { send, rerender, nonce } = await openFrame();
    const { port, request } = fakePort();
    await send({ aoeBridge: 1, id: "r", method: "ready", params: { nonce } }, [port]);
    rerender(<Host readOnly />);
    await request({ aoeBridge: 1, id: 2, method: "action", params: { method: "move" } });
    expect(port.postMessage).toHaveBeenLastCalledWith(
      expect.objectContaining({ id: 2, error: expect.objectContaining({ code: "read_only" }) }),
    );
    expect(h.action).not.toHaveBeenCalled();
  });

  it("opens the split on openSession and gives the page its full size back on Close", async () => {
    // The old toggle's preference, which nothing reads any more.
    localStorage.setItem("aoe-plugin-page-split:acme.kit/board", "false");
    const { frame, port, request } = await readyFrame();
    const closed = { sessionId: null, splitView: true };
    expect(pushes(port, "selection")).toEqual([closed]);
    expect(screen.queryByTestId("plugin-page-split-session")).toBeNull();

    await request(openSession("s"));
    expect(screen.getByText("session s")).toBeTruthy();
    expect(screen.getByTestId("plugin-page-split-title").textContent).toBe("Title s");
    expect(h.openSession).not.toHaveBeenCalled();
    expect(pushes(port, "selection")).toEqual([closed, { sessionId: "s", splitView: true }]);

    // Maximized, the page hides but stays mounted, and the divider and the side button go.
    fireEvent.click(screen.getByRole("button", { name: "Maximize session" }));
    expect(frame.parentElement!.className).toContain("hidden");
    expect(screen.getByTestId("plugin-page-split-session").style.height).toBe("100%");
    expect(screen.getByTestId("plugin-page-split-resize").hidden).toBe(true);
    expect(screen.queryByRole("button", { name: /^Show session/ })).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "Restore split" }));
    expect(frame.parentElement!.className).not.toContain("hidden");

    fireEvent.click(screen.getByRole("button", { name: "Open full" }));
    expect(h.openSession.mock.calls).toEqual([["s", "/session/s"]]);

    // Closed while maximized, the same session opens in the split again.
    fireEvent.click(screen.getByRole("button", { name: "Maximize session" }));
    fireEvent.click(screen.getByRole("button", { name: "Close session" }));
    expect(screen.queryByTestId("plugin-page-split-session")).toBeNull();
    expect(screen.queryByTestId("plugin-page-split-resize")).toBeNull();
    expect(frame.parentElement!.className).not.toContain("hidden");
    expect(pushes(port, "selection").at(-1)).toEqual(closed);
    await request(openSession("s"));
    expect(screen.getByRole("button", { name: "Maximize session" })).toBeTruthy();

    h.renderSession.mockReturnValue(null);
    await request(openSession("gone"));
    expect(screen.getByText("Session not found")).toBeTruthy();
    expect(screen.getByTestId("plugin-page-frame")).toBe(frame);
  });

  it("moves focus to the page when the split closes with it, and leaves focus elsewhere alone", async () => {
    const { frame, request } = await readyFrame();
    frame.focus();
    await request(openSession("s"));
    expect(document.activeElement).toBe(frame);

    const close = () => screen.getByRole("button", { name: "Close session" });
    close().focus();
    fireEvent.click(close());
    expect(document.activeElement).toBe(frame);

    const outside = document.body.appendChild(document.createElement("button"));
    await request(openSession("s"));
    outside.focus();
    fireEvent.click(close());
    expect(document.activeElement).toBe(outside);
    outside.remove();
  });

  it("opens the session page in a new tab on newTab, leaving the split alone", async () => {
    const { request } = await readyFrame();
    await request(openSession("s", { newTab: true }));
    expect(h.openTab.mock.calls).toEqual([["s"]]);
    expect(screen.queryByTestId("plugin-page-split-session")).toBeNull();

    await request(openSession("u", { newTab: false }));
    await request(openSession("t", { newTab: true }));
    expect(h.openTab.mock.calls).toEqual([["s"], ["t"]]);
    expect(screen.getByText("session u")).toBeTruthy();
    expect(h.openSession).not.toHaveBeenCalled();
  });

  it("publishes only the session the split pane shows, never a pending one it does not show", async () => {
    const paneSession = renderHook(() => useSplitPaneSession()).result;
    h.mint.mockResolvedValue(true);
    h.pages = [{ ...board, split_view: undefined }];
    const plain = render(<Host initial="s" />);
    await screen.findByTestId("plugin-page-frame");
    expect(paneSession.current).toBeNull();
    plain.unmount();

    h.pages = [board];
    const split = render(<Host initial="s" />);
    expect(await screen.findByText("session s")).toBeTruthy();
    expect(paneSession.current).toBe("s");
    fireEvent.click(screen.getByRole("button", { name: "Close session" }));
    expect(paneSession.current).toBeNull();
    split.unmount();
    expect(paneSession.current).toBeNull();
  });

  it.each([
    { name: "a page that does not declare split_view", page: { ...board, split_view: undefined }, wide: true },
    { name: "a narrow window", page: board, wide: false },
  ])("navigates by route on openSession in $name", async ({ page, wide }) => {
    h.pages = [page];
    h.wide = wide;
    const { port, request } = await readyFrame();
    expect(pushes(port, "selection")).toEqual([{ sessionId: null, splitView: false }]);
    await request(openSession("u/v"));
    expect(h.openSession.mock.calls).toEqual([["u/v", "/session/u%2Fv"]]);
    expect(screen.queryByTestId("plugin-page-split-session")).toBeNull();
    expect(pushes(port, "selection")).toHaveLength(1);
  });

  it("keeps a reloaded split's session while the first poll has not named the page yet", async () => {
    h.pages = null;
    h.mint.mockResolvedValue(true);
    const { rerender } = render(<Host initial="s" />);
    h.pages = [board];
    rerender(<Host initial="s" />);
    expect(await screen.findByText("session s")).toBeTruthy();
  });

  it("closes the split on a narrowed viewport and tells the page, which keeps its full size once widened", async () => {
    const { port, request, rerender } = await readyFrame();
    await request(openSession("s"));
    h.wide = false;
    rerender(<Host />);
    expect(screen.queryByTestId("plugin-page-split-session")).toBeNull();
    h.wide = true;
    rerender(<Host />);
    expect(screen.queryByTestId("plugin-page-split-session")).toBeNull();
    expect(pushes(port, "selection")).toEqual([
      { sessionId: null, splitView: true },
      { sessionId: "s", splitView: true },
      { sessionId: null, splitView: false },
      { sessionId: null, splitView: true },
    ]);
  });

  it("drops the split's session when the frame reloads itself and takes the pane with it", async () => {
    const { frame, request } = await readyFrame();
    fireEvent.load(frame);
    await request({ aoeBridge: 1, id: 2, method: "openSession", params: { id: "s" } });
    expect(screen.getByText("session s")).toBeTruthy();
    fireEvent.load(frame);
    expect(screen.queryByText("session s")).toBeNull();
    fireEvent.click(screen.getByText("Reopen"));
    await screen.findByTestId("plugin-page-frame");
    expect(screen.queryByTestId("plugin-page-split-session")).toBeNull();
  });

  it("saves the split height a divider drag settles on, clamped", async () => {
    const { request } = await readyFrame();
    await request(openSession("s"));
    const pane = screen.getByTestId("plugin-page-split-session");
    const container = pane.parentElement!;
    container.getBoundingClientRect = () => ({ bottom: 1000, height: 1000 }) as DOMRect;
    fireEvent.mouseDown(screen.getByTestId("plugin-page-split-resize"));
    expect(screen.getByTestId("plugin-page-frame").className).toContain("pointer-events-none");
    fireEvent.mouseMove(document, { clientY: 700 });
    expect(pane.style.height).toBe("30%");
    fireEvent.mouseMove(document, { clientY: 50 });
    fireEvent.mouseUp(document);
    expect(pane.style.height).toBe("80%");
    expect(localStorage.getItem("aoe-plugin-page-split-height")).toBe("0.8");
    expect(screen.getByTestId("plugin-page-frame").className).not.toContain("pointer-events-none");
  });

  it("resizes the split from the keyboard within its bounds, saving each step", async () => {
    const { request } = await readyFrame();
    await request(openSession("s"));
    const divider = screen.getByRole("separator", { name: "Resize split" });
    const pane = screen.getByTestId("plugin-page-split-session");
    expect(divider.tabIndex).toBe(0);
    expect(divider.getAttribute("aria-valuenow")).toBe("50");

    fireEvent.keyDown(divider, { key: "ArrowUp" });
    expect(pane.style.height).toBe("55%");
    expect(divider.getAttribute("aria-valuenow")).toBe("55");
    expect(localStorage.getItem("aoe-plugin-page-split-height")).toBe("0.55");
    fireEvent.keyDown(divider, { key: "ArrowDown" });
    fireEvent.keyDown(divider, { key: "ArrowDown" });
    expect(pane.style.height).toBe("45%");
    fireEvent.keyDown(divider, { key: "End" });
    fireEvent.keyDown(divider, { key: "ArrowUp" });
    expect(pane.style.height).toBe("80%");
    fireEvent.keyDown(divider, { key: "Home" });
    expect(pane.style.height).toBe("20%");
    expect(localStorage.getItem("aoe-plugin-page-split-height")).toBe("0.2");
  });

  it("shows the session beside the page when chosen, remembered per page and sized apart from below", async () => {
    const { frame, port, request, rerender } = await readyFrame();
    await request(openSession("s"));
    const pane = screen.getByTestId("plugin-page-split-session");
    const view = screen.getByText("session s");
    const divider = screen.getByRole("separator", { name: "Resize split" });
    expect(divider.getAttribute("aria-orientation")).toBe("horizontal");
    fireEvent.keyDown(divider, { key: "ArrowUp" });
    expect(pane.style.height).toBe("55%");

    fireEvent.click(screen.getByRole("button", { name: "Show session beside" }));
    expect(localStorage.getItem("aoe-plugin-page-split-beside:acme.kit/board")).toBe("true");
    // Where the pane sits is the viewer's business, so the page hears nothing.
    expect(pushes(port, "selection")).toHaveLength(2);
    expect(divider.getAttribute("aria-orientation")).toBe("vertical");
    expect([pane.style.width, pane.style.height]).toEqual(["50%", ""]);
    // The other axis' arrows do nothing.
    fireEvent.keyDown(divider, { key: "ArrowUp" });
    expect(pane.style.width).toBe("50%");
    fireEvent.keyDown(divider, { key: "ArrowLeft" });
    expect(pane.style.width).toBe("55%");
    fireEvent.keyDown(divider, { key: "ArrowRight" });
    fireEvent.keyDown(divider, { key: "ArrowRight" });
    expect(pane.style.width).toBe("45%");
    fireEvent.keyDown(divider, { key: "End" });
    expect(pane.style.width).toBe("80%");
    fireEvent.keyDown(divider, { key: "Home" });
    expect(pane.style.width).toBe("20%");

    pane.parentElement!.getBoundingClientRect = () => ({ right: 1000, width: 1000 }) as DOMRect;
    fireEvent.mouseDown(divider);
    fireEvent.mouseMove(document, { clientX: 700 });
    fireEvent.mouseUp(document);
    expect(pane.style.width).toBe("30%");
    expect(localStorage.getItem("aoe-plugin-page-split-width")).toBe("0.3");
    expect(localStorage.getItem("aoe-plugin-page-split-height")).toBe("0.55");

    fireEvent.click(screen.getByRole("button", { name: "Maximize session" }));
    expect(pane.style.width).toBe("100%");
    fireEvent.click(screen.getByRole("button", { name: "Restore split" }));

    // Without room for two columns it goes below, the choice kept.
    h.roomForBeside = false;
    rerender(<Host />);
    expect([pane.style.width, pane.style.height]).toEqual(["", "55%"]);
    expect(screen.queryByRole("button", { name: /^Show session/ })).toBeNull();
    h.roomForBeside = true;
    rerender(<Host />);
    expect(pane.style.width).toBe("30%");

    expect(screen.getByTestId("plugin-page-frame")).toBe(frame);
    expect(screen.getByText("session s")).toBe(view);
  });

  it("ends a drag and hands focus on when the window narrows past the room for two columns", async () => {
    localStorage.setItem("aoe-plugin-page-split-beside:acme.kit/board", "true");
    const { request, rerender } = await readyFrame();
    await request(openSession("s"));
    const pane = screen.getByTestId("plugin-page-split-session");
    pane.parentElement!.getBoundingClientRect = () =>
      ({ right: 1000, width: 1000, bottom: 800, height: 800 }) as DOMRect;
    screen.getByRole("button", { name: "Show session below" }).focus();
    fireEvent.mouseDown(screen.getByRole("separator", { name: "Resize split" }));
    fireEvent.mouseMove(document, { clientX: 700 });

    h.roomForBeside = false;
    rerender(<Host />);
    expect(localStorage.getItem("aoe-plugin-page-split-width")).toBe("0.3");
    expect(document.activeElement).toBe(screen.getByRole("button", { name: "Maximize session" }));
    // The drag is over: neither side follows the mouse, even once there is room again.
    fireEvent.mouseMove(document, { clientX: 500, clientY: 200 });
    expect(pane.style.height).toBe("50%");
    h.roomForBeside = true;
    rerender(<Host />);
    fireEvent.mouseMove(document, { clientX: 500, clientY: 200 });
    expect(pane.style.width).toBe("30%");
  });

  it("reopens a page with the side its viewer chose", async () => {
    localStorage.setItem("aoe-plugin-page-split-beside:acme.kit/board", "true");
    localStorage.setItem("aoe-plugin-page-split-width", "0.35");
    const { request } = await readyFrame();
    await request(openSession("s"));
    expect(screen.getByTestId("plugin-page-split-session").style.width).toBe("35%");
    fireEvent.click(screen.getByRole("button", { name: "Show session below" }));
    expect(localStorage.getItem("aoe-plugin-page-split-beside:acme.kit/board")).toBe("false");
    expect(screen.getByTestId("plugin-page-split-session").style.height).toBe("50%");
  });

  it("opens the host session menu at the frame's offset and replies with the pick", async () => {
    h.sessions.mockResolvedValue({ sessions: [{ id: "s" }] });
    const { frame, port, request } = await readyFrame();
    frame.getBoundingClientRect = () => ({ left: 100, top: 48, width: 300, height: 200 }) as DOMRect;
    const items = [{ id: "move:done", label: "Move to Done" }];
    await request({ aoeBridge: 1, id: 2, method: "session.contextMenu", params: { id: "s", x: 10, y: 20, items } });
    await waitFor(() => expect(h.renderSessionMenu).toHaveBeenCalled());
    const first = h.renderSessionMenu.mock.lastCall![0];
    expect(first).toMatchObject({ sessionId: "s", x: 110, y: 68, items, source: "Board" });

    // A second menu supersedes the first, which resolves with nothing picked.
    // Clamped to the frame, so a page cannot float the menu over the rest of the dashboard.
    await request({ aoeBridge: 1, id: 3, method: "session.contextMenu", params: { id: "s", x: 5000, y: 5000 } });
    await waitFor(() =>
      expect(h.renderSessionMenu.mock.lastCall![0]).toMatchObject({ key: first.key + 1, x: 400, y: 248 }),
    );
    await waitFor(() => expect(port.postMessage).toHaveBeenCalledWith({ aoeBridge: 1, id: 2, result: null }));
    act(() => h.renderSessionMenu.mock.lastCall![0].onClose("move:done"));
    await waitFor(() => expect(port.postMessage).toHaveBeenCalledWith({ aoeBridge: 1, id: 3, result: "move:done" }));

    await request({ aoeBridge: 1, id: 4, method: "session.contextMenu", params: { id: "other", x: 0, y: 0 } });
    await waitFor(() =>
      expect(port.postMessage).toHaveBeenCalledWith(
        expect.objectContaining({ id: 4, error: expect.objectContaining({ code: "invalid_params" }) }),
      ),
    );
  });

  it("drops the host session menu when the frame loads a second document", async () => {
    h.sessions.mockResolvedValue({ sessions: [{ id: "s" }] });
    h.renderSessionMenu.mockReturnValue(<div data-testid="host-menu" />);
    const { frame, request } = await readyFrame();
    fireEvent.load(frame);
    await request({ aoeBridge: 1, id: 2, method: "session.contextMenu", params: { id: "s", x: 0, y: 0 } });
    await screen.findByTestId("host-menu");
    fireEvent.load(frame);
    expect(screen.queryByTestId("host-menu")).toBeNull();
  });

  it("opens no menu for a call still checking its session when the frame reloads", async () => {
    let listed!: (v: unknown) => void;
    h.sessions.mockReturnValue(new Promise((resolve) => (listed = resolve)));
    const { frame, request } = await readyFrame();
    fireEvent.load(frame);
    await request({ aoeBridge: 1, id: 2, method: "session.contextMenu", params: { id: "s", x: 0, y: 0 } });
    await waitFor(() => expect(h.sessions).toHaveBeenCalled());
    fireEvent.load(frame);
    await act(async () => listed({ sessions: [{ id: "s" }] }));
    expect(h.renderSessionMenu).not.toHaveBeenCalled();
  });

  it("shifts a sidebar touch into the frame, reports focus, and blurs when the drawer engages", async () => {
    h.pages = [{ ...board, placement: "sidebar" }];
    const width = window.innerWidth;
    Object.defineProperty(window, "innerWidth", { configurable: true, value: 400 });
    const { frame, request, port } = await readyFrame();
    vi.spyOn(frame, "getBoundingClientRect").mockReturnValue({
      left: 10,
      top: 20,
      width: 300,
      height: 200,
      right: 310,
      bottom: 220,
      x: 10,
      y: 20,
      toJSON: () => ({}),
    });
    const onAction = vi.fn();
    const tracker = renderHook(() =>
      useDrawerSwipe({ sidebarOpen: false, panelsOpen: false, panelsAvailable: false }, onAction),
    );
    await request({
      aoeBridge: 1,
      id: 2,
      method: "input.touch",
      params: { phase: "start", x: 40, y: 50, time: 0, roomLeft: false, roomRight: false, selection: false },
    });
    await request({
      aoeBridge: 1,
      id: 3,
      method: "input.touch",
      params: { phase: "move", x: 200, y: 50, time: 0, roomLeft: false, roomRight: false, selection: false },
    });
    expect(onAction).toHaveBeenCalledWith("open-sidebar");
    expect(port.postMessage).toHaveBeenCalledWith({ aoeBridge: 1, id: 3, result: null });
    expect(port.postMessage).toHaveBeenCalledWith({ aoeBridge: 1, event: "blur", data: {} });

    const seen: unknown[] = [];
    const onKey = (event: Event) => seen.push((event as CustomEvent).detail);
    window.addEventListener("aoe-page-key", onKey);
    const key = {
      aoeBridge: 1,
      method: "input.key",
      params: {
        key: "k",
        code: "KeyK",
        meta: false,
        ctrl: true,
        alt: false,
        shift: false,
        repeat: false,
        typing: true,
      },
    };
    await request({ ...key, id: 4 });
    expect(seen).toEqual([]);
    frame.focus();
    await request({ ...key, id: 5 });
    expect(seen[0]).toMatchObject({ key: "k", ctrlKey: true, typing: true });
    window.removeEventListener("aoe-page-key", onKey);

    port.postMessage.mockClear();
    await request({ aoeBridge: 1, method: "input.focus", params: { keyboard: false } });
    expect(mayHaveSoftKeyboard(frame)).toBe(false);
    await request({ aoeBridge: 1, method: "input.focus", params: { keyboard: true } });
    expect(mayHaveSoftKeyboard(frame)).toBe(true);
    await request({ aoeBridge: 1, method: "input.focus", params: { keyboard: "yes" } });
    expect(port.postMessage).not.toHaveBeenCalled();

    tracker.unmount();
    Object.defineProperty(window, "innerWidth", { configurable: true, value: width });
    feedDrawerSwipe({ phase: "end", x: 0, y: 0, time: 0, roomLeft: false, roomRight: false, selection: false });
  });

  it("a header page swipe does not open or blur, and closing the frame drops a live drag", async () => {
    const width = window.innerWidth;
    Object.defineProperty(window, "innerWidth", { configurable: true, value: 400 });
    const header = await readyFrame();
    const onAction = vi.fn();
    const tracker = renderHook(() =>
      useDrawerSwipe({ sidebarOpen: false, panelsOpen: false, panelsAvailable: false }, onAction),
    );
    const field = document.createElement("input");
    document.body.appendChild(field);
    field.focus();
    await header.request({
      aoeBridge: 1,
      id: 2,
      method: "input.touch",
      params: { phase: "start", x: 40, y: 50, time: 0, roomLeft: false, roomRight: false, selection: false },
    });
    await header.request({
      aoeBridge: 1,
      id: 3,
      method: "input.touch",
      params: { phase: "move", x: 200, y: 50, time: 0, roomLeft: false, roomRight: false, selection: false },
    });
    expect(onAction).not.toHaveBeenCalled();
    expect(document.activeElement).toBe(field);
    expect(header.port.postMessage.mock.calls.some(([message]) => message.event === "blur")).toBe(false);
    field.remove();
    header.unmount();
    tracker.unmount();

    h.pages = [{ ...board, placement: "sidebar" }];
    const sidebar = await readyFrame();
    const track = vi.fn();
    const action = vi.fn();
    const drag = renderHook(() =>
      useDrawerSwipe({ sidebarOpen: false, panelsOpen: false, panelsAvailable: false }, action, track),
    );
    vi.spyOn(sidebar.frame, "getBoundingClientRect").mockReturnValue({
      left: 10,
      top: 20,
      width: 300,
      height: 200,
      right: 310,
      bottom: 220,
      x: 10,
      y: 20,
      toJSON: () => ({}),
    });
    await sidebar.request({
      aoeBridge: 1,
      id: 2,
      method: "input.touch",
      params: { phase: "start", x: 40, y: 40, time: 0, roomLeft: false, roomRight: false, selection: false },
    });
    await sidebar.request({
      aoeBridge: 1,
      id: 3,
      method: "input.touch",
      params: { phase: "move", x: 220, y: 40, time: 0, roomLeft: false, roomRight: false, selection: false },
    });
    expect(track).toHaveBeenCalledWith(expect.any(Number), false);
    sidebar.unmount();
    expect(track).toHaveBeenCalledWith(null, false);
    expect(action).not.toHaveBeenCalled();
    drag.unmount();
    Object.defineProperty(window, "innerWidth", { configurable: true, value: width });
  });

  describe("header tabs", () => {
    const list = [
      { id: "all", title: "All", icon: "layout-grid", count: 7 },
      { id: "build", title: "Build desk", icon: "hammer", label: "Build desk, paused" },
      { id: "manage", title: "Manage desks", icon: "settings-2", iconOnly: true },
    ];
    const ask = (tabs: unknown, selected: string | null = "all") => ({
      aoeBridge: 1,
      id: "t",
      method: "header.tabs",
      params: { tabs, selected },
    });
    const reply = (port: ReturnType<typeof fakePort>["port"]) =>
      port.postMessage.mock.calls.map(([m]) => m).findLast((m) => m.id === "t");
    const selectedTab = () => screen.getByRole("tab", { selected: true });

    beforeEach(() => {
      h.pages = [{ ...board, placement: "sidebar" }];
    });

    it("replace the title on a read-only dashboard, and an empty list brings it back", async () => {
      const { port, request } = await readyFrame(<Host readOnly />);
      expect(headerSlot.textContent).toContain("Board");
      await request(ask(list));
      expect(reply(port)).toEqual({ aoeBridge: 1, id: "t", result: null });
      expect(within(headerSlot).getByRole("tablist", { name: "Board" })).toBeTruthy();
      expect(screen.getAllByRole("tab").map((t) => t.getAttribute("aria-label"))).toEqual([
        "All",
        "Build desk, paused",
        "Manage desks",
      ]);
      expect(selectedTab().textContent).toBe("All7");
      expect(within(headerSlot).queryByTitle("Board")).toBeNull();
      await request(ask([]));
      expect(screen.queryByRole("tablist")).toBeNull();
      expect(within(headerSlot).getByTitle("Board")).toBeTruthy();
    });

    it("stay as they were after a bad list", async () => {
      const { port, request } = await readyFrame();
      await request(ask(list));
      await request(ask([{ id: "x" }]));
      expect(reply(port)).toMatchObject({ error: { code: "invalid_params" } });
      expect(screen.getAllByRole("tab")).toHaveLength(3);
    });

    it("tell the page of every pick, the selected one's too, and mark it at once", async () => {
      const { port, request } = await readyFrame();
      await request(ask(list));
      fireEvent.click(screen.getByRole("tab", { name: "Build desk, paused" }));
      expect(selectedTab().getAttribute("aria-label")).toBe("Build desk, paused");
      fireEvent.click(selectedTab());
      expect(pushes(port, "tab")).toEqual([{ id: "build" }, { id: "build" }]);
      expect(h.action).not.toHaveBeenCalled();
      // The page has the last word.
      await request(ask(list, "gone"));
      expect(screen.queryByRole("tab", { selected: true })).toBeNull();
    });

    it("move with the arrow keys, Home and End, from one tab stop", async () => {
      const { port, request } = await readyFrame();
      await request(ask(list));
      selectedTab().focus();
      for (const [key, id] of [
        ["ArrowLeft", "manage"],
        ["ArrowRight", "all"],
        ["ArrowRight", "build"],
        ["End", "manage"],
        ["Home", "all"],
      ]) {
        fireEvent.keyDown(document.activeElement!, { key });
        expect(pushes(port, "tab").at(-1)).toEqual({ id });
        expect(document.activeElement).toBe(selectedTab());
        expect(screen.getAllByRole("tab").filter((t) => t.tabIndex === 0)).toEqual([selectedTab()]);
      }
    });

    it("draw a single tab as a heading, and a single tab beside an icon-only one as tabs", async () => {
      const { request } = await readyFrame();
      await request(ask([list[0]]));
      expect(screen.queryByRole("tablist")).toBeNull();
      expect(within(headerSlot).getByRole("heading", { level: 1 }).textContent).toBe("All7");
      await request(ask([list[0], list[2]]));
      expect(screen.getAllByRole("tab")).toHaveLength(2);
    });

    it("go when the page reloads itself, and an answer to the old channel does not bring them back", async () => {
      const { frame, request } = await readyFrame();
      fireEvent.load(frame);
      await request(ask(list));
      fireEvent.load(frame);
      expect(screen.queryByRole("tablist")).toBeNull();
      expect(within(headerSlot).getByTitle("Board")).toBeTruthy();
      await request(ask(list));
      expect(screen.queryByRole("tablist")).toBeNull();
    });

    it("bring a page hidden by a maximized session back before telling it", async () => {
      const { port, request } = await readyFrame(<Host initial="s1" />);
      await request(ask(list));
      fireEvent.click(screen.getByRole("button", { name: "Maximize session" }));
      expect(screen.getByRole("button", { name: "Restore split" })).toBeTruthy();
      fireEvent.click(selectedTab());
      expect(screen.getByRole("button", { name: "Maximize session" })).toBeTruthy();
      expect(pushes(port, "tab")).toEqual([{ id: "all" }]);
    });

    it("keep icon-only tabs in a phone's menu, where a pick puts the tab in the bar", async () => {
      h.wide = false;
      const { port, request } = await readyFrame();
      await request(ask(list));
      expect(screen.getAllByRole("tab").map((t) => t.getAttribute("aria-label"))).toEqual([
        "All",
        "Build desk, paused",
      ]);
      fireEvent.click(screen.getByRole("button", { name: "1 more tab" }));
      fireEvent.click(screen.getByRole("menuitem", { name: "Manage desks" }));
      expect(screen.queryByRole("menu")).toBeNull();
      expect(pushes(port, "tab")).toEqual([{ id: "manage" }]);
      expect(selectedTab().textContent).toBe("Manage desks");
      expect(document.activeElement).toBe(selectedTab());
    });

    it.each([
      { control: "a menu item", role: "menuitem", name: "Manage desks", to: "Manage desks" },
      { control: "the +N button", role: "button", name: "1 more tab", to: "All" },
    ])("take the focus of $control that goes once every tab fits", async ({ role, name, to }) => {
      h.wide = false;
      const { request, rerender } = await readyFrame();
      await request(ask(list));
      fireEvent.click(screen.getByRole("button", { name: "1 more tab" }));
      screen.getByRole(role, { name }).focus();
      h.wide = true;
      rerender(<Host />);
      expect(screen.queryByRole("button", { name: "1 more tab" })).toBeNull();
      expect(document.activeElement).toBe(screen.getByRole("tab", { name: to }));
    });

    it("keep their focus when the bar moves to the page's own row and back, and take none from elsewhere", async () => {
      h.pages = [board];
      const { request, rerender, frame } = await readyFrame();
      await request(ask(list));
      const move = (wide: boolean) => {
        h.wide = wide;
        act(() => setHeaderPageSlot(wide ? headerSlot : null));
        rerender(<Host />);
        expect(headerSlot.contains(selectedTab())).toBe(wide);
      };
      selectedTab().focus();
      for (const wide of [false, true]) {
        move(wide);
        expect(document.activeElement).toBe(selectedTab());
      }
      frame.focus();
      for (const wide of [false, true]) {
        move(wide);
        expect(document.activeElement).toBe(frame);
      }
    });

    it("leave focus alone when the page takes them away and asks again", async () => {
      const { request } = await readyFrame();
      await request(ask(list));
      selectedTab().focus();
      await request(ask([]));
      await request(ask(list));
      expect(document.activeElement).toBe(document.body);
    });
  });
});
