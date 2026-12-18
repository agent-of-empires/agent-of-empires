// @vitest-environment jsdom

import type { RefObject } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import type { useLiveTerminal } from "../../hooks/useLiveTerminal";
import { LiveTerminalView } from "../LiveTerminalView";
import { makeSession } from "./fixtures";

const live = vi.hoisted(() => ({
  state: {
    connected: true,
    reconnecting: false,
    retryCount: 0,
    frame: null,
    reading: false,
    isOwner: false,
    ownerKnown: true,
    ownerKind: null,
    transport: null,
    transportReason: null,
    paneDead: false,
    stats: { frames: 0, patches: 0, wireBytes: 0, resyncs: 0 },
  },
  sendData: vi.fn((_data: string) => false),
  sendPaste: vi.fn((_text: string, _submit: boolean) => false),
  claim: vi.fn(),
  claimAfterResize: vi.fn((_deadlineMs: number) => {}),
  typed: null as ((data: string) => boolean) | null,
  inputFailure: null as ((reason: "disconnected" | "unconfirmed") => void) | null,
}));

vi.mock("../../hooks/useLiveTerminal", () => ({
  useLiveTerminal: (...args: Parameters<typeof useLiveTerminal>) => {
    live.inputFailure = args[5] ?? null;
    return {
      state: live.state,
      manualReconnect: vi.fn(),
      reconnectAndClaim: vi.fn(),
      sendData: live.sendData,
      sendPaste: live.sendPaste,
      maxRetries: 7,
      claim: live.claim,
      claimAfterResize: live.claimAfterResize,
    };
  },
}));
vi.mock("../../hooks/useIsCoarsePointer", () => ({ useIsCoarsePointer: () => false }));
vi.mock("../../hooks/useMobileKeyboard", () => ({
  useMobileKeyboard: () => ({ keyboardHeight: 0, keyboardOpen: false }),
}));
vi.mock("../../lib/api", () => ({
  ensureSession: async () => ({ ok: true, message: null }),
  ensureTerminal: async () => ({ ok: true, message: null }),
  pasteImage: vi.fn(),
  isStartRefusal: () => false,
}));
vi.mock("../MobileLiveTerminal", () => ({
  MobileLiveTerminal: ({
    inputRef,
    sendData,
  }: {
    inputRef: RefObject<HTMLTextAreaElement | null>;
    sendData: (data: string) => boolean;
  }) => {
    live.typed = sendData;
    return <textarea aria-label="Live terminal input" ref={inputRef} />;
  },
}));

beforeEach(() => {
  Object.assign(live.state, { connected: true, isOwner: false, ownerKnown: true, reconnecting: false, retryCount: 0 });
  window.localStorage.clear();
});
afterEach(() => {
  cleanup();
  vi.useRealTimers();
});

const strip = () => document.querySelector<HTMLElement>("[data-live-control-strip]");
const status = () => strip()?.querySelector('[role="status"]')?.textContent;
const View = () => <LiveTerminalView session={makeSession({ id: "s1", status: "Running" })} readOnly={false} />;
const typeBlocked = () => act(() => void live.typed?.("x"));
const mount = async () => {
  const utils = render(<View />);
  await screen.findByLabelText("Live terminal input");
  return utils;
};

describe("LiveTerminalView control strip", () => {
  it("brings the strip back when the claim isn't granted, and keeps it hidden once it is", async () => {
    const { rerender } = await mount();
    vi.useFakeTimers();
    fireEvent.click(screen.getByRole("button", { name: "Take control" }));
    act(() => vi.advanceTimersByTime(4999));
    expect(strip()).toBeNull();
    act(() => vi.advanceTimersByTime(1));
    expect(status()).toBe("Open in another window. Take control to type.");

    fireEvent.click(screen.getByRole("button", { name: "Take control" }));
    live.state.isOwner = true;
    rerender(<View />);
    // Control lost again later: the strip is back at once.
    live.state.isOwner = false;
    rerender(<View />);
    expect(status()).toBe("Open in another window. Take control to type.");
  });

  it("shows a refused write without taking control away from the owner", async () => {
    live.state.isOwner = true;
    await mount();
    expect(strip()).toBeNull();
    act(() => live.inputFailure?.("unconfirmed"));
    expect(status()).toBe("Terminal input was not confirmed.");
    expect(screen.queryByRole("button", { name: "Take control" })).toBeNull();
  });

  it("reports rejected keys while an open redial is still waiting for ownership", async () => {
    Object.assign(live.state, { connected: true, ownerKnown: false });
    await mount();
    typeBlocked();
    expect(status()).toBe("Not sent: still connecting.");
  });

  it("reports rejected keys only before the reconnect banner appears", async () => {
    const { rerender } = await mount();
    vi.useFakeTimers();
    Object.assign(live.state, { connected: false, ownerKnown: false, reconnecting: true });
    rerender(<View />);
    typeBlocked();
    expect(status()).toBe("Not sent: terminal not connected.");
    act(() => vi.advanceTimersByTime(1500));
    typeBlocked();
    act(() => vi.advanceTimersByTime(500));
    expect(screen.getByText("Reconnecting…")).toBeTruthy();
    expect(strip()).toBeNull();
    typeBlocked();
    expect(strip()).toBeNull();
    Object.assign(live.state, { reconnecting: false, retryCount: 7 });
    rerender(<View />);
    expect(screen.getByText("Connection lost")).toBeTruthy();
    typeBlocked();
    expect(strip()).toBeNull();
    Object.assign(live.state, { connected: true, ownerKnown: true, isOwner: true, retryCount: 0 });
    rerender(<View />);
    expect(strip()).toBeNull();
  });
});
