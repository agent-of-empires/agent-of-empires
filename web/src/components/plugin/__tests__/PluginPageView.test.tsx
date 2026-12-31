// @vitest-environment jsdom

import { act, fireEvent, render, renderHook, screen, waitFor, within } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, onTestFinished, vi } from "vitest";
import type { PluginPage, SpeechStatus } from "../../../lib/api";
import type { ResolvedTheme } from "../../../lib/theme";
import { setResolvedTheme } from "../../../lib/theme";
import { setHeaderPageSlot } from "../../../lib/headerSlot";
import { useEffect, useState, type ReactNode } from "react";
import { PageRowCount } from "../PluginPageButtons";
import { PluginPageView } from "../PluginPageView";
import { PluginUiProvider } from "../../../lib/pluginUiContext";
import { feedDrawerSwipe, useDrawerSwipe } from "../../../hooks/useDrawerSwipe";
import { mayHaveSoftKeyboard } from "../../../lib/editingFocus";
import { microphoneInUse, NoSound, startRecorder } from "../../../lib/speechRecorder";
import { toastBus, type ToastApi } from "../../../lib/toastBus";
import { useSplitPaneSession } from "../../../lib/splitPaneSession";
import type { SessionMenuRequest } from "../PluginSessionMenu";
import { READ_RETRY_PAUSE_MS } from "../../../lib/readRetry";

const h = vi.hoisted(() => ({
  wide: true,
  roomForBeside: true,
  pages: null as PluginPage[] | null,
  speech: null as SpeechStatus | null,
  mint: vi.fn<(url: string) => Promise<string | null>>(),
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
  NAVIGATE_EVENT: "aoe-navigate",
  requestOpenSession: (id: string, path?: string) => h.openSession(id, path),
  openSessionTab: (id: string) => h.openTab(id),
}));
vi.mock("../../../lib/pluginUiContext", async (importActual) => ({
  ...(await importActual<typeof import("../../../lib/pluginUiContext")>()),
  usePluginPages: () => h.pages,
}));
vi.mock("../../../lib/speechRecorder");
vi.mock("../../../lib/api", () => ({
  fetchSpeech: () => Promise.resolve(h.speech),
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
  h.mint.mockResolvedValue(board.url);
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
  h.speech = null;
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
  vi.useRealTimers();
  vi.unstubAllGlobals();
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
    let resolve!: (src: string) => void;
    h.mint.mockReturnValue(new Promise((r) => (resolve = r)));
    view();
    expect(h.mint).toHaveBeenCalledWith(board.url);
    expect(screen.queryByTestId("plugin-page-frame")).toBeNull();
    resolve(`${board.url}?ticket=t1`);
    const frame = await screen.findByTestId("plugin-page-frame");
    expect(frame.getAttribute("sandbox")).toBe("allow-scripts allow-downloads");
    expect(frame.getAttribute("referrerpolicy")).toBe("no-referrer");
    expect(frame.getAttribute("src")).toMatch(new RegExp(`^${board.url}\\?ticket=t1#[0-9a-f]{32}$`));
  });

  it.each([
    { name: "a page no active plugin declares", pages: [], src: board.url, text: "Page not found" },
    { name: "a failed ticket mint", pages: [board], src: null, text: "This page could not be opened" },
  ])("shows an empty state for $name", async ({ pages, src, text }) => {
    h.pages = pages;
    h.mint.mockResolvedValue(src);
    view();
    expect(await screen.findByText(text)).toBeTruthy();
    expect(screen.queryByTestId("plugin-page-frame")).toBeNull();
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
    expect(port.postMessage).toHaveBeenCalledWith({
      aoeBridge: 1,
      id: "r",
      result: null,
      tapNonce: expect.any(String),
    });
    const late = fakePort();
    await send({ aoeBridge: 1, id: "r2", method: "ready", params: { nonce } }, [late.port]);
    expect(late.port.onmessage).toBeNull();

    await request({ aoeBridge: 1, id: 3, method: "sessions.list" });
    await waitFor(() => expect(port.postMessage).toHaveBeenCalledWith({ aoeBridge: 1, id: 3, result: [{ id: "s" }] }));
    expect(h.sessions.mock.calls).toEqual([["acme.kit"]]);
  });

  it("reads plugins.uiState once more after a pause when the Daemon was not reached", async () => {
    // A returning phone's first read fails before its network is back; the call must answer, not fail.
    h.uiState.mockResolvedValueOnce(null).mockResolvedValue({ entries: [], notifications: [], pages: [] });
    const { port, request } = await readyFrame();
    vi.useFakeTimers();
    await request({ aoeBridge: 1, id: 7, method: "plugins.uiState" });
    await act(async () => {
      await vi.advanceTimersByTimeAsync(READ_RETRY_PAUSE_MS);
    });
    expect(port.postMessage.mock.lastCall![0]).toStrictEqual({
      aoeBridge: 1,
      id: 7,
      result: { entries: [], notifications: [], pages: [] },
    });
    const sent = port.postMessage.mock.calls.map(([m]) => m).filter((m) => m.id === 7);
    expect(sent).toHaveLength(1);
  });

  it("shows a page's read in the sidebar at once, and no older poll's answer after it", async () => {
    const counted = (count: number) => ({
      entries: [{ plugin_id: board.plugin_id, slot: "page", id: board.id, payload: { aoe: { count } } }],
      notifications: [],
    });
    let answerPoll!: (state: unknown) => void;
    h.uiState.mockReturnValueOnce(new Promise((r) => (answerPoll = r))).mockResolvedValue(counted(2));
    const { request } = await readyFrame(
      <PluginUiProvider>
        <PageRowCount page={board} />
        <Host />
      </PluginUiProvider>,
    );
    await request({ aoeBridge: 1, id: 3, method: "plugins.uiState" });
    expect((await screen.findByTestId("plugin-page-count")).textContent).toBe("2");
    await act(async () => answerPoll(counted(3)));
    expect(screen.getByTestId("plugin-page-count").textContent).toBe("2");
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
    h.mint.mockResolvedValue(board.url);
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
    h.mint.mockResolvedValue(board.url);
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
    // Choosing the same search result again changes no URL.
    const open = (path: string) =>
      act(() => window.dispatchEvent(new CustomEvent("aoe-navigate", { detail: { path } })));
    for (const path of ["board?link=two", "other?link=two", "board?link=three"]) open(`/plugins/acme.kit/${path}`);
    rerender(<Host link={null} />);
    expect(pushes(port, "link")).toEqual([{ link: "two" }, { link: "two" }, { link: null }]);
    expect(screen.getByTestId("plugin-page-frame")).toBe(frame);
  });

  it("pushes context again when the modes change on an open page, with its current link", async () => {
    h.pages = [{ ...board, deep_link: true }];
    h.mint.mockResolvedValue(board.url);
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

  it("tells a featured page that it may load web images", async () => {
    h.pages = [{ ...board, web_images: true }];
    const { port } = await readyFrame();
    expect(pushes(port, "context").map((c) => c.webImages)).toEqual([true]);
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
        pageUpdated: false,
        pluginId: "acme.kit",
        pageId: "board",
        bridgeVersion: 1,
        link: null,
        webLinks: false,
        webImages: false,
        inputBridge: true,
        headerTabs: true,
        inlineMedia: true,
        workerRequests: true,
        speech: false,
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

  it("gives up on a frame that never loads, and Retry opens a fresh hidden one", async () => {
    vi.useFakeTimers();
    try {
      h.mint.mockResolvedValue(board.url);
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

  it("gives the frame of a page's own reload the full time to load", async () => {
    vi.useFakeTimers();
    try {
      h.mint.mockResolvedValue(board.url);
      h.pages = [{ ...board, revision: "one" }];
      const { rerender } = view();
      await act(async () => {});
      const frame = screen.getByTestId("plugin-page-frame") as HTMLIFrameElement;
      const { port, request } = fakePort();
      const ready = new MessageEvent("message", {
        data: { aoeBridge: 1, id: "r", method: "ready", params: { nonce: new URL(frame.src).hash.slice(1) } },
        source: frame.contentWindow,
      });
      Object.defineProperty(ready, "ports", { value: [port] });
      act(() => void window.dispatchEvent(ready));
      act(() => vi.advanceTimersByTime(14_000));
      h.pages = [{ ...board, revision: "two" }];
      rerender(<Host />);
      await request({ aoeBridge: 1, id: "n", method: "reload" });
      await act(async () => {});
      const next = screen.getByTestId("plugin-page-frame");
      expect(next).not.toBe(frame);
      act(() => vi.advanceTimersByTime(14_999));
      expect(screen.getByTestId("plugin-page-frame")).toBe(next);
      act(() => vi.advanceTimersByTime(1));
      expect(screen.getByText("This page did not load")).toBeTruthy();
    } finally {
      vi.useRealTimers();
    }
  });

  it("says so when the frame could not sign in, and Retry opens it with a new ticket", async () => {
    const { send } = await openFrame();
    await send({ aoeBridge: 1, id: 0, method: "signInFailed" });
    expect(screen.queryByTestId("plugin-page-frame")).toBeNull();
    expect(screen.getByText("This page could not sign in")).toBeTruthy();
    h.mint.mockResolvedValue(`${board.url}?ticket=t2`);
    fireEvent.click(screen.getByText("Retry"));
    const retried = await screen.findByTestId("plugin-page-frame");
    expect(retried.getAttribute("src")).toMatch(new RegExp(`^${board.url}\\?ticket=t2#[0-9a-f]{32}$`));
  });

  it("keeps the keyboard's place in the view when Retry goes away with the focus", async () => {
    const { frame, send } = await openFrame();
    const shell = screen.getByTestId("plugin-page-view");
    await send({ aoeBridge: 1, id: 0, method: "signInFailed" });
    screen.getByText("Retry").focus();
    fireEvent.click(screen.getByText("Retry"));
    expect(document.activeElement).toBe(shell);
    const retried = await screen.findByTestId("plugin-page-frame");
    expect(retried).not.toBe(frame);

    // A click that left the focus elsewhere does not move it.
    fireEvent.load(retried);
    fireEvent.load(retried);
    const elsewhere = document.body.appendChild(document.createElement("button"));
    onTestFinished(() => elsewhere.remove());
    elsewhere.focus();
    fireEvent.click(screen.getByText("Reopen"));
    expect(document.activeElement).toBe(elsewhere);
  });

  it("starts over with a new ticket when its plugin goes and comes back", async () => {
    vi.useFakeTimers();
    try {
      h.mint.mockResolvedValue(board.url);
      const { rerender } = view();
      await act(async () => {});
      const comeBack = async () => {
        h.pages = [];
        rerender(<Host />);
        h.pages = [board];
        rerender(<Host />);
        expect(screen.queryByTestId("plugin-page-frame")).toBeNull();
        await act(async () => {});
        return screen.getByTestId("plugin-page-frame");
      };
      act(() => vi.advanceTimersByTime(15_000));
      expect(screen.getByText("This page did not load")).toBeTruthy();
      const afterStall = await comeBack();
      fireEvent.load(afterStall);
      expect(afterStall.classList).not.toContain("invisible");
      expect((await comeBack()).classList).toContain("invisible");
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

  it("tells an open page of a new version, and swaps the frame with its session when the page asks", async () => {
    h.pages = [{ ...board, revision: "one" }];
    const { frame, port, request, rerender } = await readyFrame();
    const updated = () => pushes(port, "context").map((c) => c.pageUpdated);
    const reload = async () => {
      await request({ aoeBridge: 1, id: "n", method: "reload" });
      return port.postMessage.mock.calls.at(-1)![0].error?.code;
    };
    await request(openSession("s"));
    expect(await reload()).toBe("failed");
    expect(h.mint).toHaveBeenCalledTimes(1);

    // The page's file could not be read: no new version to load.
    h.pages = [{ ...board, revision: null }];
    rerender(<Host />);
    expect(updated()).toEqual([false]);
    h.pages = [{ ...board, revision: "two" }];
    rerender(<Host />);
    expect(updated()).toEqual([false, true]);
    h.mint.mockResolvedValueOnce(null);
    expect(await reload()).toBe("failed");
    expect(screen.getByTestId("plugin-page-frame")).toBe(frame);

    const session = screen.getByText("session s");
    h.sessions.mockResolvedValue({ sessions: [{ id: "s" }] });
    h.renderSessionMenu.mockReturnValue(<div data-testid="host-menu" />);
    await request({ aoeBridge: 1, id: "m", method: "session.contextMenu", params: { id: "s", x: 0, y: 0 } });
    await screen.findByTestId("host-menu");
    await reload();
    expect(screen.queryByTestId("host-menu")).toBeNull();
    const next = screen.getByTestId("plugin-page-frame") as HTMLIFrameElement;
    expect(next).not.toBe(frame);
    expect(next.src).not.toBe(frame.src);
    expect(port.close).toHaveBeenCalled();
    expect(screen.getByText("session s")).toBe(session);
    fireEvent.load(next);
    expect(next.classList).not.toContain("invisible");

    const channel = fakePort();
    const event = new MessageEvent("message", {
      data: { aoeBridge: 1, id: "r", method: "ready", params: { nonce: new URL(next.src).hash.slice(1) } },
      source: next.contentWindow,
    });
    Object.defineProperty(event, "ports", { value: [channel.port] });
    act(() => void window.dispatchEvent(event));
    expect(pushes(channel.port, "context").map((c) => c.pageUpdated)).toEqual([false]);
  });

  it("opens the page anew when an update drops its link permission, and offers a new one for its next reload", async () => {
    const granted = { ...board, capabilities: [...board.capabilities, "browser_open"] };
    const frameNow = async () => (await screen.findByTestId("plugin-page-frame")) as HTMLIFrameElement;
    const popups = (f: HTMLIFrameElement) => f.getAttribute("sandbox")!.includes("allow-popups");
    h.sessions.mockResolvedValue({ sessions: [{ id: "s" }] });
    h.renderSessionMenu.mockReturnValue(<div data-testid="host-menu" />);
    h.pages = [board];
    const { frame, port, request, rerender, unmount } = await readyFrame();
    h.pages = [granted];
    rerender(<Host />);
    expect(await frameNow()).toBe(frame);
    expect(popups(frame)).toBe(false);
    expect(pushes(port, "context").map((c) => [c.pageUpdated, c.webLinks])).toEqual([
      [false, false],
      [true, false],
    ]);
    await request({ aoeBridge: 1, id: "n", method: "reload" });
    expect(await frameNow()).not.toBe(frame);
    expect(popups(await frameNow())).toBe(true);
    unmount();

    h.mint.mockClear();
    const open = await readyFrame();
    await open.request({ aoeBridge: 1, id: "m", method: "session.contextMenu", params: { id: "s", x: 0, y: 0 } });
    await screen.findByTestId("host-menu");
    h.pages = [board];
    open.rerender(<Host />);
    const next = await frameNow();
    expect(next).not.toBe(open.frame);
    expect(next.src).not.toBe(open.frame.src);
    expect(popups(next)).toBe(false);
    expect(h.mint).toHaveBeenCalledTimes(2);
    expect(open.port.close).toHaveBeenCalled();
    expect(screen.queryByTestId("host-menu")).toBeNull();
  });

  it("offers a reload when an update with the same HTML gains web images, and reopens the page when it loses them", async () => {
    const featured = { ...board, web_images: true };
    const frameNow = async () => (await screen.findByTestId("plugin-page-frame")) as HTMLIFrameElement;
    h.pages = [board];
    const { frame, port, request, rerender, unmount } = await readyFrame();
    h.pages = [featured];
    rerender(<Host />);
    expect(await frameNow()).toBe(frame);
    expect(pushes(port, "context").map((c) => [c.pageUpdated, c.webImages])).toEqual([
      [false, false],
      [true, false],
    ]);
    await request({ aoeBridge: 1, id: "n", method: "reload" });
    expect(await frameNow()).not.toBe(frame);
    unmount();

    const open = await readyFrame();
    h.pages = [board];
    open.rerender(<Host />);
    expect(await frameNow()).not.toBe(open.frame);
  });

  it("archives and trashes the target session, showing Trash warnings to the user", async () => {
    const info = vi.fn();
    toastBus.handler = { info } as unknown as ToastApi;
    onTestFinished(() => void (toastBus.handler = null));
    h.pages = [{ ...board, capabilities: ["session.read", "session.write"] }];
    h.sessions.mockResolvedValue({ sessions: [{ id: "s" }] });
    h.archive.mockResolvedValue({ id: "s" });
    const warnings = ["Trash destination is occupied; move those files before retrying", "Worktree kept at /tmp/s"];
    h.trash.mockResolvedValueOnce({ id: "s" }).mockResolvedValueOnce(null).mockResolvedValueOnce({ id: "s", warnings });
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
    await request({ aoeBridge: 1, id: 5, method: "session.trash", params: { id: "s" } });
    await waitFor(() => expect(port.postMessage).toHaveBeenCalledWith({ aoeBridge: 1, id: 5, result: null }));
    expect(info.mock.calls.map(([warning]) => warning)).toEqual(warnings);
    expect(port.postMessage).toHaveBeenCalledWith({ aoeBridge: 1, id: 2, result: null });
    expect(h.archive.mock.calls).toEqual([["s", true]]);
    expect(h.trash.mock.calls).toEqual([["s"], ["s"], ["s"]]);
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

  describe("dictation", () => {
    const granted = { ...board, capabilities: ["speech.input"] };
    const press = (name: string) => act(async () => screen.getByRole("button", { name }).click());
    async function record(params = {}) {
      h.pages = [granted];
      const cancel = vi.fn();
      const answers: { ok: boolean; text: string; message?: string; code?: string }[] = [];
      const heard = vi.fn(() => (answers.length ? Promise.resolve(answers.shift()) : new Promise(() => {})));
      let draft!: (text: string, settled?: number) => void;
      vi.mocked(startRecorder).mockImplementation(async (_options, { onDraft }) => {
        draft = onDraft;
        return {
          levels: [1, 1],
          stop: () => heard,
          cancel,
        } as never;
      });
      const opened = await readyFrame();
      const ask = (method: string, params = {}) =>
        opened.request({ aoeBridge: 1, id: method, method: `speech.${method}`, params });
      // The second one arrives before the first has rendered.
      await act(async () => void (await Promise.all([ask("start", { hints: ["Desks"], ...params }), ask("start")])));
      const last = () => pushes(opened.port, "speech").at(-1);
      await waitFor(() => expect(last()).toMatchObject({ state: "recording" }));
      act(() => draft("run clipy", 4));
      return { ...opened, ask, answers, heard, cancel, last };
    }

    it("gives the page the text as it grows and the final one, and draws the row itself", async () => {
      const { answers, last, port } = await record();
      expect(vi.mocked(startRecorder).mock.lastCall![0].hints).toContain("Desks");
      expect(last()).toEqual({ id: 1, state: "recording", text: "run clipy", settled: 4 });
      expect(port.postMessage).toHaveBeenCalledWith(
        expect.objectContaining({ id: "start", error: expect.objectContaining({ code: "busy" }) }),
      );

      answers.push({ ok: true, text: "Run Clippy." });
      expect(screen.queryByRole("button", { name: "Stop and send" })).toBeNull();
      // In one act, as when a cloud provider heard all of it already: `finishing` never renders.
      await press("Stop dictating");
      await waitFor(() => expect(last()).toEqual({ id: 1, state: "done", text: "Run Clippy.", settled: 11 }));
      expect(screen.queryByRole("button", { name: /dictat/i })).toBeNull();
    });

    it("records from a call through the window, within the message that may carry a tap", async () => {
      h.pages = [granted];
      const { port, nonce, frame, rerender } = await readyFrame();
      await waitFor(() => expect(pushes(port, "context").at(-1)).toMatchObject({ speech: true }));
      const { tapNonce } = port.postMessage.mock.calls[0]![0];
      const call = (id: string, more = {}, source: Window | null = frame.contentWindow) => {
        const data = { aoeBridge: 1, id, method: "speech.start", params: {}, tapNonce, ...more };
        window.dispatchEvent(new MessageEvent("message", { data, source, origin: "null" }));
      };
      // Another window, a document without the port, and a call that needs no tap.
      act(() => call("other window", {}, window));
      act(() => call("no nonce", { tapNonce: undefined }));
      act(() => call("the nonce in the page's address", { tapNonce: nonce }));
      act(() => call("not speech", { method: "sessions.list" }));
      expect(h.sessions).not.toHaveBeenCalled();
      expect(startRecorder).not.toHaveBeenCalled();

      act(() => {
        call("tap");
        // Not a task later, when WebKit has forgotten the tap.
        expect(startRecorder).toHaveBeenCalledTimes(1);
        call("again");
      });
      const answers = () => port.postMessage.mock.calls.map(([m]) => m).filter((m) => m.id !== undefined);
      await waitFor(() => expect(answers()).toHaveLength(3));
      expect(answers().slice(1)).toEqual([
        { aoeBridge: 1, id: "tap", result: { id: 1 } },
        expect.objectContaining({ id: "again", error: expect.objectContaining({ code: "busy" }) }),
      ]);

      rerender(<Host readOnly />);
      act(() => call("read-only"));
      expect(answers().at(-1)).toMatchObject({ id: "read-only", error: { code: "read_only" } });
      expect(startRecorder).toHaveBeenCalledTimes(1);
    });

    it("tells the page to send only after the row's arrow, and only with a final text", async () => {
      const { ask, answers, last } = await record({ send: true });
      answers.push({ ok: false, text: "", message: "Busy." }, { ok: true, text: "Run Clippy." });
      await press("Stop and send");
      await waitFor(() => expect(last()).toMatchObject({ state: "failed" }));
      await press("Try again");
      await waitFor(() => expect(last()).toEqual({ id: 1, state: "done", text: "Run Clippy.", settled: 11 }));

      for (const [name, sent] of [
        ["Stop and send", { send: true }],
        ["Stop dictating", {}],
      ] as const) {
        await ask("start", { send: true });
        await screen.findByRole("button", { name });
        answers.push({ ok: true, text: "And push." });
        await press(name);
        await waitFor(() => expect(last()).toMatchObject({ state: "done" }));
        expect(last()).toEqual({ id: expect.any(Number), state: "done", text: "And push.", settled: 9, ...sent });
      }
    });

    it("puts the row on the strip the page names, and at the bottom while it does not fit the frame", async () => {
      let resized!: () => void;
      vi.stubGlobal(
        "ResizeObserver",
        class {
          constructor(done: () => void) {
            resized = done;
          }
          observe() {}
          disconnect() {}
        },
      );
      const { ask, unmount } = await record();
      const row = screen.getByTestId("plugin-page-dictation");
      let height = 600;
      vi.spyOn(row.parentElement!, "clientWidth", "get").mockReturnValue(390);
      vi.spyOn(row.parentElement!, "clientHeight", "get").mockImplementation(() => height);
      act(() => resized());
      const at = () => [row.style.left, row.style.top, row.style.width];
      const bottom = ["", "", ""];
      const strip = { x: 20, y: 100, width: 300, height: 32 };
      expect(at()).toEqual(bottom);
      await ask("place", { id: 1, strip });
      expect(at()).toEqual(["20px", "132px", "300px"]);
      // Its own surface, whatever the page paints below.
      expect(row.className).toContain("bg-surface-850");
      for (const out of [
        null,
        { ...strip, width: 90 },
        { ...strip, height: 4 },
        { ...strip, x: 100 },
        { ...strip, x: -20 },
        { ...strip, y: -20 },
        { ...strip, y: 590 },
      ]) {
        await ask("place", { id: 1, strip: out });
        expect(at(), JSON.stringify(out)).toEqual(bottom);
        await ask("place", { id: 1, strip });
      }
      // A keyboard or the split makes the frame shorter, whatever the page says.
      height = 120;
      act(() => resized());
      expect(at()).toEqual(bottom);
      height = 600;
      act(() => resized());
      await ask("place", { id: 7, strip: null });
      expect(at()[0]).toBe("20px");
      await ask("cancel", { id: 1 });
      await ask("start");
      expect(at()).toEqual(bottom);
      unmount();
      expect(resized).not.toThrow();
    });

    it("says that a pressed arrow sent nothing when the page cancels, and forgets it for the next recording", async () => {
      const error = vi.fn();
      toastBus.handler = { error } as unknown as ToastApi;
      onTestFinished(() => void (toastBus.handler = null));
      const { ask, answers, last } = await record({ send: true });
      await press("Stop and send");
      expect(error).not.toHaveBeenCalled();
      await act(async () => void (await Promise.all([ask("cancel", { id: 1 }), ask("start", { send: true })])));
      expect(error).toHaveBeenCalledExactlyOnceWith(expect.stringContaining("not sent"));
      await waitFor(() => expect(last()).toMatchObject({ state: "recording" }));
      answers.push({ ok: true, text: "Run Clippy." });
      await press("Stop dictating");
      await waitFor(() => expect(last()).toMatchObject({ state: "done" }));
      expect(last()).not.toHaveProperty("send");
      await ask("start", { send: true });
      await ask("cancel", { id: 3 });
      expect(error).toHaveBeenCalledOnce();
    });

    it("stops in full screen, which covers the row, and starts none there", async () => {
      const { ask, answers, last, port } = await record();
      answers.push({ ok: true, text: "Run Clippy." });
      const full = vi.fn(() => document.body as Element | null);
      Object.defineProperty(document, "fullscreenElement", { configurable: true, get: full });
      onTestFinished(() => void Reflect.deleteProperty(document, "fullscreenElement"));
      act(() => void document.dispatchEvent(new Event("fullscreenchange")));
      await waitFor(() => expect(last()).toMatchObject({ state: "done", text: "Run Clippy." }));
      await ask("start");
      expect(port.postMessage).toHaveBeenLastCalledWith(
        expect.objectContaining({ id: "start", error: expect.objectContaining({ code: "failed" }) }),
      );
      full.mockReturnValue(null);
      act(() => void document.dispatchEvent(new Event("fullscreenchange")));
      await ask("start");
      await waitFor(() => expect(last()).toMatchObject({ id: 2, state: "recording" }));
    });

    it("keeps the focus of a button that goes: at Try again after a failure, then back in the page", async () => {
      const { ask, answers, frame, heard, last } = await record();
      answers.push({ ok: false, text: "", message: "Busy." });
      screen.getByRole("button", { name: "Stop dictating" }).focus();
      await press("Stop dictating");
      const again = await screen.findByRole("button", { name: "Try again" });
      expect(document.activeElement).toBe(again);
      const final = Promise.withResolvers<{ ok: boolean; text: string }>();
      heard.mockReturnValueOnce(final.promise);
      await press("Try again");
      // Escape reaches the row while the text is on its way.
      expect(screen.getByTestId("plugin-page-dictation").contains(document.activeElement)).toBe(true);
      await act(async () => final.resolve({ ok: true, text: "Run Clippy." }));
      await waitFor(() => expect(last()).toMatchObject({ state: "done" }));
      expect(document.activeElement).toBe(frame);

      // The next recording leaves it there, also when it is nowhere.
      const other = document.body.appendChild(document.createElement("button"));
      for (const [id, place] of [
        [2, frame],
        [3, document.body],
      ] as const) {
        if (place === document.body) {
          other.focus();
          other.remove();
        }
        answers.push({ ok: true, text: "And push." });
        await ask("start");
        await screen.findByRole("button", { name: "Stop dictating" });
        expect(document.activeElement).toBe(place);
        await press("Stop dictating");
        await waitFor(() => expect(last()).toMatchObject({ id, state: "done" }));
        expect(document.activeElement).toBe(place);
      }
    });

    it("keeps the draft of a failed recording for another try, and leaves nothing after a cancelled one", async () => {
      const { answers, last } = await record();
      answers.push({ ok: false, text: "", message: "The Speech server is busy." });
      await press("Stop dictating");
      await waitFor(() => expect(last()).toEqual({ id: 1, state: "failed", text: "run clipy", settled: 4 }));
      expect(screen.getByRole("alert").textContent).toContain("The Speech server is busy.");

      await press("Try again");
      expect(last()).toMatchObject({ state: "finishing" });
      await press("Cancel dictation");
      expect(last()).toEqual({ id: 1, state: "cancelled", text: "", settled: 0 });
    });

    it.each([
      ["the row's Close", () => press("Close"), { id: 1, state: "done", text: "run clipy", settled: 4 }],
      [
        "the page's cancel",
        (ask: Awaited<ReturnType<typeof record>>["ask"]) => ask("cancel", { id: 1 }),
        { id: 1, state: "failed", text: "run clipy", settled: 4 },
      ],
    ])("%s after a failure lets go of the sound and leaves the page its draft", async (_, end, left) => {
      const { ask, answers, cancel, last } = await record();
      answers.push({ ok: false, text: "", message: "Busy." });
      await press("Stop dictating");
      await screen.findByRole("button", { name: "Try again" });
      expect(screen.queryByRole("button", { name: "Dictate" })).toBeNull();
      await end(ask);
      expect(cancel).toHaveBeenCalled();
      expect(screen.queryByRole("alert")).toBeNull();
      expect(last()).toEqual(left);
    });

    it.each(["stop", "cancel"])("a %s right behind the start ends it, and the page hears so", async (method) => {
      h.pages = [granted];
      vi.mocked(startRecorder).mockReturnValue(new Promise(() => {}));
      const { port, request } = await readyFrame();
      const ask = (method: string, params = {}) =>
        request({ aoeBridge: 1, id: method, method: `speech.${method}`, params });
      await act(async () => void (await Promise.all([ask("start"), ask(method, { id: 1 })])));
      expect(vi.mocked(startRecorder).mock.lastCall![0].signal.aborted).toBe(true);
      expect(pushes(port, "speech")).toEqual([{ id: 1, state: "cancelled", text: "", settled: 0 }]);
      await ask("start");
      expect(pushes(port, "speech").at(-1)).toMatchObject({ id: 2, state: "opening" });
    });

    it("ends a recording whose permission goes while its start arrives", async () => {
      h.pages = [granted];
      vi.mocked(startRecorder)
        .mockClear()
        .mockReturnValue(new Promise(() => {}));
      let turn!: (readOnly: boolean) => void;
      const Turning = () => {
        const [readOnly, set] = useState(false);
        useEffect(() => void (turn = set), []);
        return <Host readOnly={readOnly} />;
      };
      const { port } = await readyFrame(<Turning />);
      await act(async () => {
        turn(true);
        port.onmessage?.({ data: { aoeBridge: 1, id: "s", method: "speech.start", params: {} } } as MessageEvent);
      });
      expect(vi.mocked(startRecorder).mock.lastCall![0].signal.aborted).toBe(true);
      expect(pushes(port, "speech").at(-1)).toMatchObject({ id: 1, state: "cancelled" });
    });

    it("takes a repeated stop once", async () => {
      const { ask, answers, heard, last } = await record();
      answers.push({ ok: false, text: "", message: "Busy." });
      await act(async () => void (await Promise.all([ask("stop", { id: 1 }), ask("stop", { id: 1 })])));
      await waitFor(() => expect(last()).toMatchObject({ state: "failed" }));
      expect(heard).toHaveBeenCalledTimes(1);
    });

    it.each([
      ["finishing", [], { state: "cancelled", text: "" }],
      ["failed", [{ ok: false, text: "", message: "Busy." }], { state: "done", text: "run clipy" }],
    ])(
      "turning read-only while %s leaves the page only a draft it already had to keep",
      async (state, answer, left) => {
        const { ask, answers, last, rerender } = await record();
        answers.push(...answer);
        await ask("stop", { id: 1 });
        await waitFor(() => expect(last()).toMatchObject({ state }));
        rerender(<Host readOnly />);
        expect(last()).toMatchObject(left);
        expect(screen.queryByRole("button", { name: /Try again|dictat/i })).toBeNull();
      },
    );

    it("drops a failed recording's sound when the next start finds no Speech server", async () => {
      const { ask, answers, cancel, last } = await record();
      answers.push({ ok: false, text: "", message: "No server.", code: "speech_not_configured" });
      await ask("stop", { id: 1 });
      await waitFor(() => expect(last()).toMatchObject({ state: "failed" }));
      fireEvent.keyDown(await screen.findByRole("dialog"), { key: "Escape" });
      await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
      await ask("start");
      expect(cancel).toHaveBeenCalled();
      await waitFor(() => expect(last()).toEqual({ id: 2, state: "cancelled", text: "", settled: 0 }));
      expect(screen.queryByRole("button", { name: "Try again" })).toBeNull();
    });

    it("stops when the maximized session hides the page, keeps the words, and starts none until it shows", async () => {
      const { answers, ask, last, port, request } = await record();
      await request(openSession("s"));
      answers.push({ ok: true, text: "Run Clippy." });
      fireEvent.click(screen.getByRole("button", { name: "Maximize session" }));
      await waitFor(() => expect(last()).toEqual({ id: 1, state: "done", text: "Run Clippy.", settled: 11 }));
      await ask("start");
      expect(port.postMessage).toHaveBeenLastCalledWith(
        expect.objectContaining({ id: "start", error: expect.objectContaining({ code: "failed" }) }),
      );
      fireEvent.click(screen.getByRole("button", { name: "Restore split" }));
      await ask("start");
      await waitFor(() => expect(last()).toMatchObject({ id: 2, state: "recording" }));
    });

    it("tells a microphone that sends no sound as a failure, and Try again records anew with the same hints", async () => {
      h.pages = [granted];
      vi.mocked(startRecorder).mockRejectedValueOnce(Object.assign(new NoSound(), { message: "No sound." }));
      const { port, request } = await readyFrame();
      const last = () => pushes(port, "speech").at(-1);
      await request({ aoeBridge: 1, id: 1, method: "speech.start", params: { hints: ["Desks"] } });
      await waitFor(() => expect(last()).toMatchObject({ id: 1, state: "failed" }));
      vi.mocked(startRecorder).mockResolvedValueOnce({ levels: [], stop: () => null, cancel: () => {} });
      // Another field records: it says so, and Try again stays.
      vi.mocked(startRecorder).mockClear();
      vi.mocked(microphoneInUse).mockReturnValueOnce(true);
      await press("Try again");
      expect(screen.getByRole("alert").textContent).toContain("Another recording is still running.");
      expect(last()).toMatchObject({ id: 1, state: "failed" });
      expect(startRecorder).not.toHaveBeenCalled();
      await press("Try again");
      await waitFor(() => expect(last()).toMatchObject({ id: 1, state: "recording" }));
      expect(vi.mocked(startRecorder).mock.lastCall![0].hints).toEqual(["Desks"]);
    });

    it("without a Speech server opens the form instead, and takes no further start while it is open", async () => {
      h.pages = [granted];
      h.speech = { connection: null, local_server: null, cloud_providers: [] };
      const { port, request } = await readyFrame();
      const start = (id: string) => request({ aoeBridge: 1, id, method: "speech.start", params: {} });
      await start("first");
      await screen.findByRole("dialog");
      expect(pushes(port, "speech")).toEqual([{ id: 1, state: "cancelled", text: "", settled: 0 }]);
      await start("second");
      expect(port.postMessage).toHaveBeenLastCalledWith(
        expect.objectContaining({ id: "second", error: expect.objectContaining({ code: "busy" }) }),
      );
    });

    it.each([
      ["brings the permission to", [board, granted]],
      ["brings the permission back to", [granted, board, granted]],
    ])("waits for the reload when an update %s an open page", async (_name, [first, ...updates]) => {
      h.pages = [first!];
      const { port, request, rerender } = await readyFrame();
      for (const update of updates) {
        h.pages = [update];
        rerender(<Host />);
      }
      expect(pushes(port, "context").at(-1)).toMatchObject({ pageUpdated: true, speech: false });
      await request({ aoeBridge: 1, id: "s", method: "speech.start", params: {} });
      expect(port.postMessage).toHaveBeenLastCalledWith(
        expect.objectContaining({ id: "s", error: expect.objectContaining({ code: "capability_denied" }) }),
      );
    });

    it.each([
      ["the page reloads itself", ({ frame }: Awaited<ReturnType<typeof record>>) => fireEvent.load(frame)],
      [
        "the dashboard turns read-only",
        ({ rerender }: Awaited<ReturnType<typeof record>>) => rerender(<Host readOnly />),
      ],
    ])("ends the recording when %s", async (_name, leave) => {
      const opened = await record();
      fireEvent.load(opened.frame);
      expect(opened.cancel).not.toHaveBeenCalled();
      leave(opened);
      expect(opened.cancel).toHaveBeenCalled();
    });
  });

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
    h.mint.mockResolvedValue(board.url);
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

  it("ends the frame at the soft keyboard, and gives it back its height when the keyboard closes", async () => {
    vi.stubGlobal("matchMedia", () => Object.assign(new EventTarget(), { matches: true }));
    const viewport = Object.assign(new EventTarget(), { height: window.innerHeight });
    vi.stubGlobal("visualViewport", viewport);
    const { frame, request } = await readyFrame();
    const keyboard = (height: number) =>
      act(() => {
        viewport.height = window.innerHeight - height;
        viewport.dispatchEvent(new Event("resize"));
      });

    frame.focus();
    await request({ aoeBridge: 1, method: "input.focus", params: { keyboard: true } });
    expect(frame.style.marginBottom).toBe("");
    keyboard(300);
    expect(frame.style.marginBottom).toBe("calc(300px + var(--safe-area-bottom))");
    // The dictation row ends with the frame.
    expect(screen.getByTestId("plugin-page-dictation").parentElement!.style.bottom).toBe(frame.style.marginBottom);

    // The session pane takes the keyboard's place below the page, and not beside it.
    await request(openSession("s1"));
    expect(frame.style.marginBottom).toBe("");
    fireEvent.click(screen.getByRole("button", { name: "Show session beside" }));
    expect(frame.style.marginBottom).toBe("calc(300px + var(--safe-area-bottom))");

    keyboard(0);
    expect(frame.style.marginBottom).toBe("");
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
    const selectedTab = () => screen.getByRole("tab", { selected: true });

    beforeEach(() => {
      h.pages = [{ ...board, placement: "sidebar" }];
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
  });
});
