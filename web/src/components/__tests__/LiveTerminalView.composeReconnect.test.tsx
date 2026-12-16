// @vitest-environment jsdom

import type { RefObject } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { LiveTerminalView } from "../LiveTerminalView";
import { installResizeObserver } from "./liveTerminalHarness";
import { makeSession } from "./fixtures";

vi.mock("../../lib/token", () => ({ getToken: () => null }));
vi.mock("../../lib/deviceBinding", () => ({ getOrCreateDeviceBindingSecret: () => "test-secret" }));
vi.mock("../../hooks/useIsCoarsePointer", () => ({ useIsCoarsePointer: () => true }));
vi.mock("../../hooks/useMobileKeyboard", () => ({
  useMobileKeyboard: () => ({ keyboardHeight: 0, keyboardOpen: false }),
}));
vi.mock("../../lib/api", () => ({
  ensureSession: vi.fn(async () => ({ ok: true, message: null })),
  ensureTerminal: vi.fn(async () => ({ ok: true })),
  pasteImage: vi.fn(),
  isStartRefusal: () => false,
  reportTelemetrySeen: vi.fn(),
}));
vi.mock("../MobileLiveTerminal", () => ({
  MobileLiveTerminal: ({ inputRef }: { inputRef: RefObject<HTMLTextAreaElement | null> }) => (
    <textarea aria-label="Live terminal input" ref={inputRef} />
  ),
}));
const resize = installResizeObserver();

class FakeWS {
  static CONNECTING = 0;
  static OPEN = 1;
  static CLOSING = 2;
  static CLOSED = 3;
  static sockets: FakeWS[] = [];
  readyState = FakeWS.CONNECTING;
  binaryType = "blob";
  onopen: ((e: Event) => void) | null = null;
  onmessage: ((e: MessageEvent) => void) | null = null;
  onclose: ((e: CloseEvent) => void) | null = null;
  sent: unknown[] = [];
  constructor() {
    FakeWS.sockets.push(this);
  }
  send(data: unknown) {
    this.sent.push(data);
  }
  close() {}
}

beforeEach(() => {
  FakeWS.sockets.length = 0;
  vi.stubGlobal("WebSocket", FakeWS);
});
afterEach(() => {
  window.localStorage.clear();
  cleanup();
  resize.clear();
  vi.unstubAllGlobals();
});

describe("LiveTerminalView compose across a reconnect", () => {
  it("keeps a refusal from a socket that is closing while the view still shows it connected, until a new socket owns the pane", async () => {
    render(<LiveTerminalView readOnly={false} session={makeSession({ id: "compose-closing" })} />);
    await waitFor(() => expect(FakeWS.sockets).toHaveLength(1));
    const open = (ws: FakeWS) =>
      act(() => {
        ws.readyState = FakeWS.OPEN;
        ws.onopen?.({} as Event);
        ws.onmessage?.({ data: JSON.stringify({ type: "size_owner", is_owner: true }) } as MessageEvent);
      });
    const old = FakeWS.sockets[0]!;
    open(old);
    fireEvent.click(await screen.findByRole("button", { name: "Compose" }));
    const text = screen.getByLabelText<HTMLTextAreaElement>("Message");
    fireEvent.input(text, { target: { value: "ship it" } });

    // What a redial's ws.close() leaves until onclose: the socket is closing, the snapshot still connected and owning.
    old.readyState = FakeWS.CLOSING;
    fireEvent.click(screen.getByRole("button", { name: "Send" }));
    const sheet = screen.getByRole("dialog", { name: /^Compose a message/ });
    expect(within(sheet).getByRole("alert").textContent, "refused at Send").toBe("Not sent: terminal not connected.");
    expect(old.sent.filter((m) => typeof m === "string" && m.includes('"paste"'))).toEqual([]);

    old.readyState = FakeWS.CLOSED;
    act(() => old.onclose?.({ code: 1006 } as CloseEvent));
    expect(within(sheet).getByRole("alert").textContent, "after onclose").toBe("Not sent: terminal not connected.");

    act(() => window.dispatchEvent(new Event("online")));
    expect(FakeWS.sockets).toHaveLength(2);
    open(FakeWS.sockets[1]!);
    expect(within(sheet).queryByRole("alert"), "a new socket owns the pane").toBeNull();
    expect(text.value).toBe("ship it");
  });

  it("says still connecting, not take control, once a reconnect replaces a non-owner socket", async () => {
    render(<LiveTerminalView readOnly={false} session={makeSession({ id: "compose-reconnect" })} />);
    await waitFor(() => expect(FakeWS.sockets).toHaveLength(1));
    const old = FakeWS.sockets[0]!;
    act(() => {
      old.readyState = FakeWS.OPEN;
      old.onopen?.({} as Event);
      old.onmessage?.({ data: JSON.stringify({ type: "size_owner", is_owner: false }) } as MessageEvent);
    });
    old.readyState = FakeWS.CLOSING;
    act(() => window.dispatchEvent(new Event("online")));
    expect(FakeWS.sockets).toHaveLength(2);

    fireEvent.click(await screen.findByRole("button", { name: "Compose" }));
    const text = screen.getByLabelText<HTMLTextAreaElement>("Message");
    fireEvent.input(text, { target: { value: "ship it" } });
    fireEvent.click(screen.getByRole("button", { name: "Send" }));
    const sheet = screen.getByRole("dialog", { name: /^Compose a message/ });
    expect(within(sheet).getByRole("alert").textContent).toBe("Not sent: still connecting.");
    expect(text.value).toBe("ship it");
  });
});
