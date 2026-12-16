// @vitest-environment jsdom

import type { RefObject } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { BLOCKED_HOLD_MS, LiveTerminalView } from "../LiveTerminalView";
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
  // What LiveTerminalView handed the terminal: typed keys and pastes go through these.
  typed: null as ((data: string) => boolean) | null,
  pasted: null as ((text: string, submit: boolean) => boolean) | null,
}));

vi.mock("../../hooks/useLiveTerminal", () => ({
  useLiveTerminal: () => ({
    state: live.state,
    manualReconnect: vi.fn(),
    reconnectAndClaim: vi.fn(),
    sendData: live.sendData,
    sendPaste: live.sendPaste,
    maxRetries: 7,
    claim: live.claim,
    claimAfterResize: live.claimAfterResize,
  }),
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
  MobileLiveTerminal: (props: {
    inputRef: RefObject<HTMLTextAreaElement | null>;
    sendData: (data: string) => boolean;
    sendPaste: (text: string, submit: boolean) => boolean;
  }) => {
    live.typed = props.sendData;
    live.pasted = props.sendPaste;
    return <textarea aria-label="Live terminal input" ref={props.inputRef} />;
  },
}));

beforeEach(() => {
  Object.assign(live.state, {
    isOwner: false,
    ownerKnown: true,
  });
  live.sendData.mockClear();
  live.sendPaste.mockClear();
  live.claim.mockClear();
  live.claimAfterResize.mockClear();
  window.localStorage.clear();
});
afterEach(() => {
  cleanup();
  vi.useRealTimers();
});

const strip = () => document.querySelector<HTMLElement>("[data-live-control-strip]");
const status = () => strip()?.querySelector('[role="status"]')?.textContent;
const View = ({ readOnly = false }) => (
  <LiveTerminalView
    session={makeSession({ id: "s1", status: "Running" })}
    readOnly={readOnly}
    surface="agent"
    terminalIndex={0}
  />
);
const mount = async (props: Parameters<typeof View>[0] = {}) => {
  const utils = render(<View {...props} />);
  await screen.findByLabelText("Live terminal input");
  return utils;
};
const typeBlocked = () => act(() => void live.typed?.("x"));

describe("LiveTerminalView control strip", () => {
  it("Take control hides the strip before it claims, so the claim resizes the pane once", async () => {
    await mount();
    const region = strip()!.querySelector('[role="status"]')!;
    expect(region.querySelector("button")).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "Take control" }));
    // The claim waits for the grid the view reports once the strip is gone.
    expect(strip()).toBeNull();
    expect(live.claimAfterResize).toHaveBeenCalledTimes(1);
    expect(live.claim).not.toHaveBeenCalled();
  });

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

  it("holds the not-sent text for 2 s after a blocked key, restarting on each one", async () => {
    await mount();
    vi.useFakeTimers();
    typeBlocked();
    expect(strip()!.dataset.liveControlStrip).toBe("hold");
    expect(status()).toBe("Not sent. Take control to type.");
    act(() => vi.advanceTimersByTime(BLOCKED_HOLD_MS - 500));
    typeBlocked();
    act(() => vi.advanceTimersByTime(BLOCKED_HOLD_MS - 1));
    expect(status()).toBe("Not sent. Take control to type.");
    act(() => vi.advanceTimersByTime(1));
    expect(status()).toBe("Open in another window. Take control to type.");
  });

  it("shows a steady read-only strip with no buttons, and its own hold text", async () => {
    Object.assign(live.state, { ownerKnown: false });
    await mount({ readOnly: true });
    expect(status()).toBe("This Daemon is read-only.");
    expect(strip()!.querySelectorAll("button")).toHaveLength(0);
    act(() => void live.pasted?.("x", false));
    expect(status()).toBe("Not sent: this Daemon is read-only.");
    expect(strip()!.className).not.toContain("ring-brand");
  });
});
