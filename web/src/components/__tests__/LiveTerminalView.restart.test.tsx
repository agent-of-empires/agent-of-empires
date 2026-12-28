// @vitest-environment jsdom

import { act, cleanup, fireEvent, render, renderHook, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { LiveTerminalView } from "../LiveTerminalView";
import { TerminalView } from "../TerminalView";
import { PairedShellPane } from "../PairedTerminal";
import { installResizeObserver } from "./liveTerminalHarness";
import { clearMobileKeyboardProxyInput, deliverMobileKeyboardProxyInput } from "../../lib/mobileKeyboardProxy";
import { makeSession } from "./fixtures";
import { useSessions } from "../../hooks/useSessions";
import type { SessionResponse } from "../../lib/types";
import * as toastBus from "../../lib/toastBus";

const { ensureSession, ensureTerminal, pasteImage, reportTelemetrySeen } = vi.hoisted(() => ({
  ensureSession: vi.fn<(...args: unknown[]) => Promise<{ ok: boolean; message?: string | null }>>(async () => ({
    ok: true,
    message: null,
  })),
  ensureTerminal: vi.fn(async () => ({ ok: true })),
  pasteImage: vi.fn<typeof import("../../lib/api").pasteImage>(),
  reportTelemetrySeen: vi.fn(),
}));

vi.mock("../../lib/token", () => ({ getToken: () => null }));
vi.mock("../../lib/deviceBinding", () => ({ getOrCreateDeviceBindingSecret: () => "test-secret" }));
vi.mock("../../hooks/useIsCoarsePointer", () => ({ useIsCoarsePointer: () => true }));
vi.mock("../../hooks/useMobileKeyboard", () => ({
  useMobileKeyboard: () => ({ keyboardHeight: 0, keyboardOpen: false }),
}));
vi.mock("../../lib/api", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../../lib/api")>();
  return {
    fetchSpeech: async () => null,
    fetchSessions: async () => null,
    ensureSession,
    ensureTerminal,
    pasteImage: pasteImage.mockImplementation(actual.pasteImage),
    PasteImageError: actual.PasteImageError,
    isStartRefusal: () => false,
    reportTelemetrySeen,
  };
});
const resize = installResizeObserver();

class FakeWS {
  static sockets: FakeWS[] = [];
  static CONNECTING = 0;
  static OPEN = 1;
  static CLOSING = 2;
  static CLOSED = 3;
  readyState = 0;
  binaryType = "blob";
  onopen: ((e: Event) => void) | null = null;
  onmessage: ((e: MessageEvent) => void) | null = null;
  onclose: ((e: CloseEvent) => void) | null = null;
  sent: Array<string | ArrayBufferView<ArrayBuffer>> = [];
  constructor(readonly url: string) {
    FakeWS.sockets.push(this);
  }
  send(data: string | ArrayBufferView<ArrayBuffer>) {
    this.sent.push(data);
  }
  open() {
    act(() => {
      this.readyState = FakeWS.OPEN;
      this.onopen?.({} as Event);
    });
  }
  deliver(payload: unknown) {
    act(() => this.onmessage?.({ data: JSON.stringify(payload) } as MessageEvent));
  }
  controls() {
    return this.sent
      .filter((data): data is string => typeof data === "string")
      .map((data) => JSON.parse(data) as Record<string, unknown>);
  }
  close() {
    this.readyState = FakeWS.CLOSED;
  }
  disconnect(code: number) {
    this.close();
    act(() => this.onclose?.(new CloseEvent("close", { code })));
  }
}

beforeEach(() => {
  FakeWS.sockets.length = 0;
  ensureSession.mockReset().mockResolvedValue({ ok: true, message: null });
  ensureTerminal.mockClear();
  pasteImage.mockClear();
  reportTelemetrySeen.mockClear();
  vi.stubGlobal("WebSocket", FakeWS);
});
afterEach(() => {
  window.localStorage.clear();
  cleanup();
  resize.clear();
  delete (window as { isSecureContext?: boolean }).isSecureContext;
  delete (navigator as { clipboard?: unknown }).clipboard;
  vi.unstubAllGlobals();
});

describe("LiveTerminalView Restart with the real hook", () => {
  it("keeps the draft when an old grant arrives before the recovery claim is refused", async () => {
    const session = makeSession({ status: "Running" });
    const view = render(<TerminalView session={session} readOnly={false} />);
    await waitFor(() => expect(FakeWS.sockets).toHaveLength(1));
    const socket = FakeWS.sockets[0]!;
    socket.open();
    socket.deliver({ type: "transport", grid: false });
    socket.deliver({ type: "size_owner", is_owner: true });
    fireEvent.click(screen.getByRole("button", { name: "Compose" }));
    fireEvent.input(screen.getByLabelText("Message"), { target: { value: "unsent draft" } });
    view.rerender(<TerminalView session={{ ...session, status: "Error" }} readOnly={false} />);
    view.rerender(<TerminalView session={session} readOnly={false} />);
    expect(mutationControls(socket).slice(-2)).toEqual([{ type: "release" }, { type: "claim_if_vacant" }]);

    socket.deliver({ type: "size_owner", is_owner: false });
    socket.deliver({ type: "size_owner", is_owner: true });
    const send = () => fireEvent.click(screen.getByRole("button", { name: "Send" }));
    send();
    socket.deliver({ type: "released" });
    socket.deliver({ type: "size_owner", is_owner: false, owner: "web" });
    expect(socket.controls().filter(({ type }) => type === "paste")).toEqual([]);
    expect(screen.getByLabelText<HTMLTextAreaElement>("Message").value).toBe("unsent draft");

    socket.deliver({ type: "size_owner", is_owner: true });
    send();
    expect(socket.controls().filter(({ type }) => type === "paste")).toEqual([
      { type: "paste", text: "unsent draft", submit: true },
    ]);
  });

  const pendingUpdates = [{ status: "Starting" }, { status: "Running", launchUnconfirmed: true }] as const;
  it.each(pendingUpdates)("keeps the draft despite an outgoing grant during $status", async (update) => {
    const session = makeSession({ status: "Running", agent_launch_at: "2026-01-01T00:00:00Z" });
    const replacement = {
      ...session,
      lifecycle_generation: session.lifecycle_generation + 1,
      agent_launch_at: "2026-01-01T00:01:00Z",
    };
    const view = render(<TerminalView session={session} readOnly={false} />);
    await waitFor(() => expect(FakeWS.sockets).toHaveLength(1));
    const old = FakeWS.sockets[0]!;
    old.open();
    old.deliver({ type: "transport", grid: false, agent_launch_at: session.agent_launch_at });
    old.deliver({ type: "size_owner", is_owner: true });
    fireEvent.click(screen.getByRole("button", { name: "Compose" }));
    fireEvent.input(screen.getByLabelText("Message"), { target: { value: "unsent draft" } });
    view.rerender(<TerminalView session={{ ...session, status: "Error" }} readOnly={false} />);
    old.deliver({ type: "released" });
    const sent = mutationControls(old);
    view.rerender(<TerminalView session={{ ...session, ...update }} readOnly={false} />);
    old.deliver({ type: "size_owner", is_owner: true });
    const send = () => fireEvent.click(screen.getByRole("button", { name: "Send" }));
    send();
    expect(screen.getByLabelText<HTMLTextAreaElement>("Message").value).toBe("unsent draft");
    view.rerender(<TerminalView session={replacement} readOnly={false} />);
    send();
    expect(mutationControls(old)).toEqual(sent);
    old.disconnect(4001);
    const fresh = FakeWS.sockets[1]!;
    fresh.open();
    fresh.deliver({ type: "transport", grid: false, agent_launch_at: replacement.agent_launch_at });
    fresh.deliver({ type: "size_owner", is_owner: true });
    expect(fresh.controls().some(({ type }) => type === "paste")).toBe(false);
    send();
    expect(fresh.controls().filter(({ type }) => type === "paste")).toEqual([
      { type: "paste", text: "unsent draft", submit: true },
    ]);
  });

  it("keeps the draft when a delayed pin and an older receipt arrive after pane replacement", async () => {
    const session = makeSession({ status: "Running", agent_launch_at: "2026-01-01T00:00:00Z" });
    const pinReply = { ...session, pinned_at: "2026-01-01T00:00:10Z" };
    const { result } = renderHook(() => useSessions());
    await act(async () => result.current.injectSession(session));
    const terminal = () => <TerminalView session={result.current.sessions[0]!} readOnly={false} />;
    const view = render(terminal());
    await waitFor(() => expect(FakeWS.sockets).toHaveLength(1));
    const old = FakeWS.sockets[0]!;
    old.open();
    old.deliver({ type: "transport", grid: false, agent_launch_at: session.agent_launch_at });
    old.deliver({ type: "size_owner", is_owner: true });
    fireEvent.click(screen.getByRole("button", { name: "Compose" }));
    fireEvent.input(screen.getByLabelText("Message"), { target: { value: "unsent draft" } });
    act(() => result.current.setSessionStatus(session.id, "Error"));
    view.rerender(terminal());
    old.deliver({ type: "released" });
    const sent = mutationControls(old);
    act(() =>
      result.current.applySessionMutation({
        session: {
          ...session,
          lifecycle_generation: session.lifecycle_generation + 1,
          agent_launch_at: "2026-01-01T00:01:00Z",
        },
        cursor: { epoch: "boot", revision: 2n },
      }),
    );
    view.rerender(terminal());
    act(() => result.current.applySession(pinReply));
    view.rerender(terminal());
    expect(mutationControls(old)).toEqual(sent);
    act(() => result.current.applySessionMutation({ session, cursor: { epoch: "boot", revision: 1n } }));
    view.rerender(terminal());
    old.deliver({ type: "size_owner", is_owner: true });
    fireEvent.click(screen.getByRole("button", { name: "Send" }));
    expect(mutationControls(old)).toEqual(sent);
    expect(screen.getByLabelText<HTMLTextAreaElement>("Message").value).toBe("unsent draft");
  });

  it("regains control on the same pane after a refused restart", async () => {
    const session = makeSession({ status: "Running", agent_launch_at: "2026-01-01T00:00:00Z" });
    const view = render(<TerminalView session={session} readOnly={false} />);
    await waitFor(() => expect(FakeWS.sockets).toHaveLength(1));
    const socket = FakeWS.sockets[0]!;
    socket.open();
    socket.deliver({ type: "transport", grid: false, agent_launch_at: session.agent_launch_at });
    socket.deliver({ type: "size_owner", is_owner: true });
    view.rerender(<TerminalView session={{ ...session, status: "Error" }} readOnly={false} />);
    socket.deliver({ type: "released" });
    const recovered = { ...session, lifecycle_generation: session.lifecycle_generation + 1 };
    view.rerender(<TerminalView session={{ ...recovered, status: "Starting" }} readOnly={false} />);
    view.rerender(<TerminalView session={{ ...recovered, status: "Error" }} readOnly={false} />);
    view.rerender(<TerminalView session={recovered} readOnly={false} />);
    expect(mutationControls(socket).slice(-2)).toEqual([{ type: "release" }, { type: "claim_if_vacant" }]);
    expect(FakeWS.sockets).toHaveLength(1);
  });

  it("restores clipboard after a transient Error but rejects the outgoing agent's late writes", async () => {
    const writeText = vi.fn();
    Object.defineProperty(window, "isSecureContext", { value: true, configurable: true });
    Object.defineProperty(navigator, "clipboard", { value: { writeText }, configurable: true });
    const session = makeSession({
      status: "Running",
      lifecycle_generation: 4,
      agent_launch_at: "2026-01-01T00:00:00Z",
    });
    const replacement = { ...session, lifecycle_generation: 5, agent_launch_at: "2026-01-01T00:01:00Z" };
    const view = render(<TerminalView session={session} readOnly={false} />);
    await waitFor(() => expect(FakeWS.sockets).toHaveLength(1));
    const old = FakeWS.sockets[0]!;
    old.open();
    old.deliver({ type: "transport", grid: false, agent_launch_at: session.agent_launch_at });
    old.deliver({ type: "size_owner", is_owner: true });
    old.deliver({ type: "clipboard", text: "visible" });
    view.rerender(<TerminalView session={{ ...session, status: "Error" }} readOnly={false} />);
    old.deliver({ type: "clipboard", text: "hidden" });
    view.rerender(<TerminalView session={session} readOnly={false} />);
    old.deliver({ type: "clipboard", text: "restored" });
    expect(writeText.mock.calls).toEqual([["visible"], ["restored"]]);
    view.rerender(<TerminalView session={{ ...session, status: "Error" }} readOnly={false} />);
    view.rerender(<TerminalView session={{ ...session, status: "Starting" }} readOnly={false} />);
    old.deliver({ type: "clipboard", text: "starting", agent_launch_at: session.agent_launch_at });
    view.rerender(<TerminalView session={{ ...session, launchUnconfirmed: true }} readOnly={false} />);
    old.deliver({ type: "clipboard", text: "late", agent_launch_at: session.agent_launch_at });
    expect(writeText.mock.calls).toEqual([["visible"], ["restored"]]);
    expect(FakeWS.sockets).toHaveLength(1);
    old.disconnect(4001);
    expect(screen.getByText("Agent exited")).toBeTruthy();
    view.rerender(<TerminalView session={replacement} readOnly={false} />);
    expect(FakeWS.sockets).toHaveLength(2);
    FakeWS.sockets[1]!.open();
    FakeWS.sockets[1]!.deliver({ type: "size_owner", is_owner: true });
    FakeWS.sockets[1]!.deliver({ type: "clipboard", text: "fresh" });
    expect(writeText.mock.calls).toEqual([["visible"], ["restored"], ["fresh"]]);
    FakeWS.sockets[1]!.deliver(frame("replacement agent"));
    expect(await screen.findByText("replacement agent")).toBeTruthy();
    expect(ensureSession).toHaveBeenCalledTimes(1);
  });

  it("redials a dead paired shell on resume", async () => {
    render(<PairedShellPane session={makeSession()} mode="host" readOnly={false} />);
    await waitFor(() => expect(FakeWS.sockets).toHaveLength(1));
    FakeWS.sockets[0]!.open();
    FakeWS.sockets[0]!.disconnect(4001);
    act(() => window.dispatchEvent(new Event("pageshow")));
    expect(FakeWS.sockets).toHaveLength(2);
    expect(ensureTerminal).toHaveBeenCalledTimes(1);
  });

  it("dials a new socket only after ensure resolves, and clears the exited strip once it opens", async () => {
    render(<LiveTerminalView readOnly={false} session={makeSession({ id: "restart" })} />);
    await waitFor(() => expect(FakeWS.sockets).toHaveLength(1));
    FakeWS.sockets[0]!.disconnect(4001);

    fireEvent.click(await screen.findByRole("button", { name: "Restart" }));
    await waitFor(() => expect(ensureSession).toHaveBeenCalledTimes(2));
    await waitFor(() => expect(FakeWS.sockets).toHaveLength(2));

    const fresh = FakeWS.sockets[1]!;
    act(() => {
      fresh.readyState = FakeWS.OPEN;
      fresh.onopen?.({} as Event);
    });
    await waitFor(() => expect(screen.queryByText("Agent exited")).toBeNull());
  });
});

const frame = (content: string, seq = 1) => ({
  type: "frame",
  seq,
  content: `${content}\n`,
  rows: 3,
  history: 0,
  cursor: null,
  altScreen: false,
  mouse: false,
  mouseSgr: false,
  pane0: null,
});
const mutationControls = (socket: FakeWS) =>
  socket
    .controls()
    .filter(({ type }) => ["claim", "claim_if_vacant", "release", "resize", "paste"].includes(String(type)));

describe("read-only live consumers with the real socket and terminal", () => {
  const running = makeSession({ status: "Running", lifecycle_generation: 4, agent_launch_at: "2026-01-01T00:00:00Z" });
  const starting = makeSession({
    ...running,
    status: "Starting",
    lifecycle_generation: 5,
    lifecycle_reservation: { op: "launch", generation: 5, at: "2026-01-01T00:01:00Z" },
  });
  const replacement = { ...running, lifecycle_generation: 5, agent_launch_at: "2026-01-01T00:01:00Z" };
  it.each(["Error", "Running"] as const)("keeps a new launch first seen as %s through Error", (status) => {
    const view = render(<TerminalView session={running} readOnly />);
    const old = FakeWS.sockets[0]!;
    old.open();
    old.deliver({ type: "transport", grid: false, agent_launch_at: running.agent_launch_at });
    if (status === "Running") view.rerender(<TerminalView session={replacement} readOnly />);
    view.rerender(<TerminalView session={{ ...replacement, status: "Error" }} readOnly />);
    old.disconnect(4001);
    expect(FakeWS.sockets).toHaveLength(1);
    view.rerender(<TerminalView session={replacement} readOnly />);
    expect(FakeWS.sockets).toHaveLength(2);
    expect(ensureSession).not.toHaveBeenCalled();
  });

  it("redials a dead agent on resume outside Starting without asking to start it", () => {
    const view = render(<TerminalView session={running} readOnly />);
    FakeWS.sockets[0]!.open();
    FakeWS.sockets[0]!.disconnect(4001);
    view.rerender(<TerminalView session={{ ...running, status: "Starting" }} readOnly />);
    act(() => window.dispatchEvent(new Event("online")));
    expect(FakeWS.sockets).toHaveLength(1);
    view.rerender(<TerminalView session={running} readOnly />);
    expect(FakeWS.sockets).toHaveLength(1);
    act(() => window.dispatchEvent(new Event("pageshow")));
    expect(FakeWS.sockets).toHaveLength(2);
    expect(ensureSession).not.toHaveBeenCalled();
  });
  it.each([
    { initial: running, close: "before launch" },
    { initial: starting, close: "during launch" },
    { initial: running, close: "after launch" },
    { initial: running, close: "after launch", capture: true },
    { initial: running, close: "after launch", retry: "before launch" },
    { initial: running, close: "after launch", retry: "after launch" },
  ])("reconnects once ($close, retry $retry, capture $capture)", async ({ initial, close, retry, capture }) => {
    const view = render(<TerminalView session={initial} readOnly />);
    const old = FakeWS.sockets[0]!;
    old.open();
    if (close === "after launch")
      old.deliver({ type: "transport", grid: false, agent_launch_at: running.agent_launch_at });
    else old.disconnect(4001);
    if (retry) {
      old.disconnect(1013);
      await waitFor(() => expect(FakeWS.sockets).toHaveLength(2));
      if (retry === "before launch") FakeWS.sockets[1]!.open();
    }
    const before = FakeWS.sockets.length;
    const launched = capture ? { ...replacement, lifecycle_generation: 6 } : replacement;
    const reserved = { op: "capture" as const, generation: 6, at: "2026-01-01T00:01:01Z" };
    view.rerender(
      <TerminalView session={capture ? { ...launched, lifecycle_reservation: reserved } : launched} readOnly />,
    );
    if (close === "after launch") {
      expect(FakeWS.sockets).toHaveLength(before);
      if (retry === "after launch") FakeWS.sockets[1]!.open();
      FakeWS.sockets.at(-1)!.disconnect(4001);
    }
    if (capture) {
      expect(FakeWS.sockets).toHaveLength(before);
      view.rerender(<TerminalView session={launched} readOnly />);
    }
    expect(FakeWS.sockets).toHaveLength(before + 1);
    const fresh = FakeWS.sockets.at(-1)!;
    fresh.open();
    expect(mutationControls(fresh)).toEqual([]);
    fresh.disconnect(4001);
    view.rerender(<TerminalView session={{ ...launched }} readOnly />);
    expect(FakeWS.sockets).toHaveLength(before + 1);
    expect(ensureSession).not.toHaveBeenCalled();
  });

  it("does not redial a replacement the retry already attached to before the list caught up", async () => {
    const view = render(<TerminalView session={running} readOnly />);
    const old = FakeWS.sockets[0]!;
    old.open();
    old.disconnect(1013);
    await waitFor(() => expect(FakeWS.sockets).toHaveLength(2));
    const retry = FakeWS.sockets[1]!;
    retry.open();
    retry.deliver({ type: "transport", grid: false, agent_launch_at: replacement.agent_launch_at });
    view.rerender(<TerminalView session={replacement} readOnly />);
    retry.disconnect(4001);
    expect(FakeWS.sockets).toHaveLength(2);
  });

  it.each(["agent", "host", "container"] as const)(
    "observes %s without ensuring or exposing writes",
    async (surface) => {
      const session = makeSession({ id: `observer-${surface}`, is_sandboxed: true });
      if (surface === "agent") render(<TerminalView session={session} readOnly />);
      else render(<PairedShellPane session={session} mode={surface} readOnly />);
      await waitFor(() => expect(FakeWS.sockets.length).toBe(1));
      const socket = FakeWS.sockets.at(-1)!;
      expect(socket.url).toContain(
        surface === "agent"
          ? "/live-ws"
          : surface === "host"
            ? "/terminal/live-ws?index=0"
            : "/container-terminal/live-ws?index=0",
      );
      expect(ensureSession).not.toHaveBeenCalled();
      expect(ensureTerminal).not.toHaveBeenCalled();
      socket.open();
      socket.deliver({ type: "size_owner", is_owner: false });
      socket.deliver(frame(`passive-${surface}`));
      expect(await screen.findByText(`passive-${surface}`)).toBeTruthy();
      expect(screen.queryByRole("button", { name: "Take control" })).toBeNull();
      expect(screen.queryByRole("button", { name: /^Compose/ })).toBeNull();
      expect(
        screen.queryByRole("button", { name: "Type in terminal. Opens the keyboard; keys go straight to row title" }),
      ).toBeNull();
      const input = screen.getByLabelText<HTMLTextAreaElement>("Live terminal input");
      expect(input.readOnly).toBe(true);
      fireEvent.keyDown(input, { key: "Enter" });
      fireEvent.paste(input, { clipboardData: { getData: () => "must not write", items: [] } });
      expect(mutationControls(socket)).toEqual([]);
      expect(socket.sent.every((data) => typeof data === "string")).toBe(true);
      expect(reportTelemetrySeen).not.toHaveBeenCalled();
      act(() => {
        socket.readyState = FakeWS.CLOSED;
        socket.onclose?.(new CloseEvent("close", { code: 4001 }));
      });
      expect(await screen.findByText(surface === "agent" ? "Agent exited" : "Shell ended")).toBeTruthy();
      expect(screen.queryByRole("button", { name: "Restart" })).toBeNull();
      expect(ensureSession).not.toHaveBeenCalled();
      expect(ensureTerminal).not.toHaveBeenCalled();
    },
  );

  it("keeps a compose draft through policy revocation and sends only a fresh writable action", async () => {
    const session = makeSession({ id: "policy-draft" });
    const view = render(<TerminalView session={session} readOnly={false} />);
    await waitFor(() => expect(FakeWS.sockets).toHaveLength(1));
    const socket = FakeWS.sockets[0]!;
    socket.open();
    socket.deliver({ type: "size_owner", is_owner: true });
    socket.deliver(frame("before-policy"));
    expect(
      await screen.findByRole("button", {
        name: "Type in terminal. Opens the keyboard; keys go straight to row title",
      }),
    ).toBeTruthy();
    fireEvent.click(await screen.findByRole("button", { name: "Compose" }));
    fireEvent.input(screen.getByLabelText("Message"), { target: { value: "keep this draft" } });
    const sent = socket.sent.length;
    view.rerender(<TerminalView session={session} readOnly />);
    expect(
      screen.queryByRole("button", { name: "Type in terminal. Opens the keyboard; keys go straight to row title" }),
    ).toBeNull();
    socket.deliver({ type: "size_owner", is_owner: false });
    socket.deliver(frame("after-policy", 2));
    expect(await screen.findByText("after-policy")).toBeTruthy();
    expect(screen.getByLabelText<HTMLTextAreaElement>("Message").value).toBe("keep this draft");
    expect(screen.getByRole<HTMLButtonElement>("button", { name: "Send" }).disabled).toBe(true);
    fireEvent.keyDown(screen.getByLabelText("Message"), { key: "Enter", ctrlKey: true });
    expect(socket.sent).toHaveLength(sent);
    expect(screen.queryByRole("button", { name: "Take control" })).toBeNull();
    expect(ensureSession).toHaveBeenCalledTimes(1);
    view.rerender(<TerminalView session={session} readOnly={false} />);
    expect(socket.sent).toHaveLength(sent);
    fireEvent.click(screen.getByRole("button", { name: "Send" }));
    expect(socket.controls().filter(({ type }) => type === "paste")).toEqual([]);
    expect(screen.getByLabelText<HTMLTextAreaElement>("Message").value).toBe("keep this draft");
    fireEvent.click(screen.getByRole("button", { name: "Minimize. Your draft is kept" }));
    fireEvent.click(screen.getByRole("button", { name: "Take control" }));
    // jsdom reports no size, so the view sends no new grid and the claim waits for its deadline.
    await waitFor(() => expect(socket.controls().at(-1)).toEqual({ type: "claim" }), { timeout: 2000 });
    socket.deliver({ type: "size_owner", is_owner: true });
    fireEvent.click(screen.getByRole("button", { name: "Compose, draft saved. Tap to continue" }));
    expect(screen.getByLabelText<HTMLTextAreaElement>("Message").value).toBe("keep this draft");
    fireEvent.click(screen.getByRole("button", { name: "Send" }));
    expect(socket.controls().filter(({ type }) => type === "paste")).toEqual([
      { type: "paste", text: "keep this draft", submit: true },
    ]);
    expect(screen.queryByRole("dialog", { name: /^Compose a message/ })).toBeNull();
  });

  it("refuses proxy edits during revocation instead of buffering them for writable restoration", async () => {
    clearMobileKeyboardProxyInput();
    const proxy = document.createElement("textarea");
    proxy.dataset.keyboardProxy = "";
    document.body.append(proxy);
    try {
      const session = makeSession({ id: "policy-proxy" });
      const view = render(<TerminalView session={session} readOnly={false} />);
      await waitFor(() => expect(FakeWS.sockets).toHaveLength(1));
      const socket = FakeWS.sockets[0]!;
      socket.open();
      socket.deliver({ type: "size_owner", is_owner: true });
      const sent = socket.sent.length;
      view.rerender(<TerminalView session={session} readOnly />);
      act(() => {
        expect(deliverMobileKeyboardProxyInput({ inputType: "edit", deleted: 0, data: "revoked" })).toBe(false);
      });
      expect(socket.sent).toHaveLength(sent);
      view.rerender(<TerminalView session={session} readOnly={false} />);
      socket.deliver({ type: "size_owner", is_owner: true });
      expect(socket.sent).toHaveLength(sent);
      act(() => {
        expect(deliverMobileKeyboardProxyInput({ inputType: "edit", deleted: 0, data: "fresh" })).toBe(true);
      });
      const bytes = socket.sent
        .filter((data): data is ArrayBufferView<ArrayBuffer> => typeof data !== "string")
        .map((data) => new TextDecoder().decode(data));
      expect(bytes).toEqual(["fresh"]);
    } finally {
      proxy.remove();
      clearMobileKeyboardProxyInput();
    }
  });

  it.each(["decoding", "response"] as const)(
    "never replays a revoked image gesture held during %s after writable restoration",
    async (phase) => {
      let finishDecode!: () => void;
      let decoded!: () => void;
      const decodingStarted = new Promise<void>((resolve) => {
        decoded = resolve;
      });
      vi.stubGlobal(
        "FileReader",
        class {
          result = "data:image/png;base64,aGk=";
          onload: (() => void) | null = null;
          readAsDataURL() {
            finishDecode = () => this.onload?.();
            decoded();
          }
        },
      );
      let finishResponse!: (response: Response) => void;
      let dispatched!: () => void;
      const httpStarted = new Promise<void>((resolve) => {
        dispatched = resolve;
      });
      const fetchSpy = vi.fn<typeof fetch>();
      fetchSpy.mockImplementationOnce(() => {
        dispatched();
        return new Promise<Response>((resolve) => {
          finishResponse = resolve;
        });
      });
      vi.stubGlobal("fetch", fetchSpy);
      const session = makeSession({ id: `revoked-image-${phase}` });
      const view = render(<TerminalView session={session} readOnly={false} />);
      await waitFor(() => expect(FakeWS.sockets).toHaveLength(1));
      const socket = FakeWS.sockets[0]!;
      socket.open();
      socket.deliver({ type: "size_owner", is_owner: true });
      const file = new File(["hi"], "img.png", { type: "image/png" });
      const imageClipboard = (text: string) => ({
        clipboardData: {
          getData: () => text,
          items: [{ kind: "file", type: file.type, getAsFile: () => file }],
        },
      });
      fireEvent.paste(screen.getByLabelText("Live terminal input"), imageClipboard("revoked caption"));
      await decodingStarted;
      const pendingUpload = pasteImage.mock.results.at(-1)!.value as Promise<string | null>;
      if (phase === "response") {
        await act(async () => {
          finishDecode();
          await httpStarted;
        });
      }
      view.rerender(<TerminalView session={session} readOnly />);
      view.rerender(<TerminalView session={session} readOnly={false} />);
      await act(async () => {
        if (phase === "decoding") finishDecode();
        else finishResponse(new Response(JSON.stringify({ path: "/wt/accepted.png" }), { status: 200 }));
        await pendingUpload;
      });
      expect(await pendingUpload).toBe(phase === "decoding" ? null : "/wt/accepted.png");
      expect(fetchSpy).toHaveBeenCalledTimes(phase === "decoding" ? 0 : 1);
      expect(socket.controls().filter(({ type }) => type === "paste")).toEqual([]);
      expect(FakeWS.sockets).toHaveLength(1);

      // A new gesture has new admission; an accepted old upload never grants a later paste.
      fetchSpy.mockReset().mockResolvedValue(new Response(JSON.stringify({ path: "/wt/fresh.png" }), { status: 200 }));
      fireEvent.paste(screen.getByLabelText("Live terminal input"), imageClipboard("fresh caption"));
      await act(async () => {
        finishDecode();
      });
      await waitFor(() =>
        expect(socket.controls().filter(({ type }) => type === "paste")).toEqual([
          { type: "paste", text: " fresh caption /wt/fresh.png ", submit: false },
        ]),
      );
      expect(fetchSpy).toHaveBeenCalledTimes(1);
    },
  );

  it.each([
    ["paste", "host", "container", 0],
    ["drop", "container", "container", 1],
  ] as const)("keeps a late image %s from reaching a different shell or tab", async (gesture, mode, next, index) => {
    const response = Promise.withResolvers<Response>();
    const upload = vi.fn<typeof fetch>(() => response.promise);
    vi.stubGlobal("fetch", upload);
    const session = makeSession({ id: "image-target", is_sandboxed: true });
    const view = render(<PairedShellPane session={session} mode={mode} readOnly={false} />);
    await waitFor(() => expect(FakeWS.sockets).toHaveLength(1));
    const original = FakeWS.sockets[0]!;
    original.open();
    original.deliver({ type: "size_owner", is_owner: true });
    const input = screen.getByLabelText("Live terminal input");
    const file = new File(["hi"], "img.png", { type: "image/png" });
    if (gesture === "paste") {
      fireEvent.paste(input, {
        clipboardData: { getData: () => "", items: [{ kind: "file", getAsFile: () => file }] },
      });
    } else {
      fireEvent.drop(input.closest("[data-live-terminal]")!, { dataTransfer: { types: ["Files"], files: [file] } });
    }
    await waitFor(() => expect(upload).toHaveBeenCalledOnce());
    expect(JSON.parse(upload.mock.calls[0]![1]!.body as string).surface).toBe(`paired-${mode}`);
    view.rerender(<PairedShellPane session={session} mode={next} terminalIndex={index} readOnly={false} />);
    await waitFor(() => expect(FakeWS.sockets).toHaveLength(2));
    const replacement = FakeWS.sockets[1]!;
    replacement.open();
    replacement.deliver({ type: "size_owner", is_owner: true });
    await act(async () => {
      response.resolve(Response.json({ path: "/wt/late.png" }));
      await pasteImage.mock.results[0]!.value;
    });
    expect(FakeWS.sockets.flatMap((socket) => socket.controls()).filter(({ type }) => type === "paste")).toEqual([]);
  });

  type Change = (view: ReturnType<typeof render>, session: SessionResponse) => void | Promise<void>;
  const to =
    (over: Partial<SessionResponse>, readOnly = false): Change =>
    (view, session) =>
      view.rerender(<TerminalView session={{ ...session, ...over }} readOnly={readOnly} />);
  const restart = { lifecycle_generation: 1, agent_launch_at: "2026-01-01T00:01:00Z" };
  const originalLaunch = "2026-01-01T00:00:00Z";
  const retrySocket = async () => {
    FakeWS.sockets[0]!.disconnect(1013);
    await waitFor(() => expect(FakeWS.sockets).toHaveLength(2));
    FakeWS.sockets[1]!.open();
    FakeWS.sockets[1]!.deliver({ type: "size_owner", is_owner: true });
  };
  const transport = (agent_launch_at: string) =>
    FakeWS.sockets.at(-1)!.deliver({ type: "transport", grid: false, agent_launch_at });
  it.each<[string, Change, boolean, Change?]>([
    ["Running to Waiting", to({ status: "Waiting" }), true],
    ["Running to Idle", to({ status: "Idle" }), true],
    ["read-only", to({}, true), false],
    ["held in Error", to({ status: "Error" }), false],
    ["agent restart", to(restart), false],
    ["socket retry before the list catches up", retrySocket, false],
    [
      "list catching up to the attached agent",
      to(restart),
      true,
      async () => {
        await retrySocket();
        transport(restart.agent_launch_at);
      },
    ],
    [
      "transport catching up after ownership",
      () => transport(restart.agent_launch_at),
      true,
      async (view, session) => {
        to(restart)(view, session);
        await retrySocket();
      },
    ],
    ["unmount", (view) => view.unmount(), false],
  ])("an image read in progress across %s", async (_name, change, uploads, prepare) => {
    let finishDecode!: () => void;
    let decoded!: () => void;
    const decodingStarted = new Promise<void>((resolve) => {
      decoded = resolve;
    });
    vi.stubGlobal(
      "FileReader",
      class {
        result = "data:image/png;base64,aGk=";
        onload: (() => void) | null = null;
        readAsDataURL() {
          finishDecode = () => this.onload?.();
          decoded();
        }
      },
    );
    const fetchSpy = vi
      .fn<typeof fetch>()
      .mockResolvedValue(new Response(JSON.stringify({ path: "/wt/kept.png" }), { status: 200 }));
    vi.stubGlobal("fetch", fetchSpy);
    const session = makeSession({ id: "status-image", status: "Running", agent_launch_at: originalLaunch });
    const view = render(<TerminalView session={session} readOnly={false} />);
    await waitFor(() => expect(FakeWS.sockets).toHaveLength(1));
    FakeWS.sockets[0]!.open();
    transport(originalLaunch);
    FakeWS.sockets[0]!.deliver({ type: "size_owner", is_owner: true });
    await prepare?.(view, session);
    const file = new File(["hi"], "img.png", { type: "image/png" });
    fireEvent.paste(screen.getByLabelText("Live terminal input"), {
      clipboardData: { getData: () => "caption", items: [{ kind: "file", type: file.type, getAsFile: () => file }] },
    });
    await decodingStarted;
    const pendingUpload = pasteImage.mock.results.at(-1)!.value as Promise<string | null>;
    await change(view, session);
    await act(async () => {
      finishDecode();
      await pendingUpload;
    });
    expect(await pendingUpload).toBe(uploads ? "/wt/kept.png" : null);
    expect(fetchSpy).toHaveBeenCalledTimes(uploads ? 1 : 0);
    expect(FakeWS.sockets.flatMap((socket) => socket.controls()).filter(({ type }) => type === "paste")).toEqual(
      uploads ? [{ type: "paste", text: " caption /wt/kept.png ", submit: false }] : [],
    );
  });

  it.each([
    ["read-only", "revoked clipboard"],
    ["read-only", ""],
    ["reconnect", "old clipboard"],
  ])(
    "reports the cancelled toolbar paste across a %s round trip and never replays %j on the next gesture",
    async (change, oldText) => {
      using notice = vi.spyOn(toastBus, "reportInfo");
      Object.defineProperty(window, "isSecureContext", { value: true, configurable: true });
      let finish!: (text: string) => void;
      let started!: () => void;
      const clipboardStarted = new Promise<void>((resolve) => {
        started = resolve;
      });
      const readText = vi.fn<() => Promise<string>>().mockImplementationOnce(() => {
        started();
        return new Promise<string>((resolve) => {
          finish = resolve;
        });
      });
      Object.defineProperty(navigator, "clipboard", { value: { readText }, configurable: true });
      const session = makeSession({ id: `revoked-clipboard-${oldText.length}` });
      const view = render(<TerminalView session={session} readOnly={false} />);
      await waitFor(() => expect(FakeWS.sockets).toHaveLength(1));
      const socket = FakeWS.sockets[0]!;
      socket.open();
      socket.deliver({ type: "size_owner", is_owner: true });
      fireEvent.click(screen.getByRole("button", { name: "Paste from clipboard" }));
      await clipboardStarted;
      if (change === "reconnect") await retrySocket();
      else {
        view.rerender(<TerminalView session={session} readOnly />);
        view.rerender(<TerminalView session={session} readOnly={false} />);
      }
      await act(async () => {
        finish(oldText);
      });
      expect(notice).toHaveBeenCalledTimes(1);
      expect(FakeWS.sockets).toHaveLength(change === "reconnect" ? 2 : 1);
      const pastes = () => FakeWS.sockets.flatMap((ws) => ws.controls()).filter(({ type }) => type === "paste");
      expect(pastes()).toEqual([]);
      expect(screen.queryByRole("dialog", { name: /^Compose a message/ })).toBeNull();
      readText.mockResolvedValueOnce("fresh clipboard");
      fireEvent.click(screen.getByRole("button", { name: "Paste from clipboard" }));
      await waitFor(() => expect(pastes()).toEqual([{ type: "paste", text: "fresh clipboard", submit: false }]));
    },
  );

  it("adopts a dispatched ensure result across revocation without ensuring again", async () => {
    let finish!: (result: { ok: boolean; message?: string | null }) => void;
    ensureSession.mockReturnValueOnce(
      new Promise((resolve) => {
        finish = resolve;
      }),
    );
    const session = makeSession({ id: "accepted-ensure" });
    const view = render(<TerminalView session={session} readOnly={false} />);
    await waitFor(() => expect(ensureSession).toHaveBeenCalledTimes(1));
    expect(FakeWS.sockets).toHaveLength(0);
    view.rerender(<TerminalView session={session} readOnly />);
    await waitFor(() => expect(FakeWS.sockets).toHaveLength(1));
    const observer = FakeWS.sockets[0]!;
    observer.open();
    observer.deliver(frame("observe while ensure settles"));
    await act(async () => {
      finish({ ok: true, message: "Accepted restart" });
    });
    expect(await screen.findByText("Accepted restart")).toBeTruthy();
    expect(mutationControls(observer)).toEqual([]);
    view.rerender(<TerminalView session={session} readOnly={false} />);
    expect(ensureSession).toHaveBeenCalledTimes(1);
    expect(FakeWS.sockets).toHaveLength(1);
  });

  it("does not turn a read-only Start status edge into a restart", async () => {
    const stopped = makeSession({ id: "readonly-start", status: "Stopped" });
    const view = render(<TerminalView session={stopped} readOnly />);
    await waitFor(() => expect(FakeWS.sockets).toHaveLength(1));
    const socket = FakeWS.sockets[0]!;
    act(() => {
      socket.readyState = FakeWS.CLOSED;
      socket.onclose?.(new CloseEvent("close", { code: 4001 }));
    });
    view.rerender(<TerminalView session={{ ...stopped, status: "Running" }} readOnly />);
    expect(await screen.findByText("Agent exited")).toBeTruthy();
    expect(screen.queryByRole("button", { name: "Restart" })).toBeNull();
    expect(ensureSession).not.toHaveBeenCalled();
    expect(FakeWS.sockets).toHaveLength(1);
  });
});
