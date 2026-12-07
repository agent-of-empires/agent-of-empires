// @vitest-environment jsdom

import type { RefObject } from "react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import { BLOCKED_HOLD_MS, LiveTerminalView } from "../LiveTerminalView";
import { HIDDEN_INPUT_SENTINEL } from "../../lib/hiddenInputDiff";
import { toastBus } from "../../lib/toastBus";
import { makeSession } from "./fixtures";

const live = vi.hoisted(() => ({
  state: {
    connected: true,
    reconnecting: false,
    retryCount: 0,
    frame: null,
    reading: false,
    isOwner: true,
    ownerKnown: true,
    transport: null,
    stats: { frames: 0, patches: 0, wireBytes: 0, resyncs: 0 },
  },
  sendData: vi.fn<(data: string) => boolean>(),
  sendPaste: vi.fn<(text: string, submit: boolean) => boolean>(),
  submitPaste: vi.fn<(text: string, submit: boolean) => boolean>(),
}));

vi.mock("../../hooks/useLiveTerminal", () => ({
  useLiveTerminal: () => ({ ...live, maxRetries: 5, manualReconnect: vi.fn(), claim: vi.fn() }),
}));
vi.mock("../../hooks/useIsCoarsePointer", () => ({ useIsCoarsePointer: () => true }));
vi.mock("../../hooks/useMobileKeyboard", () => ({
  useMobileKeyboard: () => ({ keyboardHeight: 0, keyboardOpen: false }),
}));
vi.mock("../../lib/api", () => ({
  ensureSession: async () => ({ ok: true, message: null }),
  ensureTerminal: async () => true,
  pasteImage: vi.fn(),
}));
vi.mock("../MobileLiveTerminal", () => ({
  MobileLiveTerminal: ({ inputRef }: { inputRef: RefObject<HTMLTextAreaElement | null> }) => (
    <textarea aria-label="Live terminal input" ref={inputRef} />
  ),
}));

afterEach(() => {
  cleanup();
  toastBus.handler = null;
  live.state.isOwner = true;
  live.state.ownerKnown = true;
  live.state.connected = true;
});

async function openCompose(sessionId: string, delivered: boolean) {
  live.sendPaste.mockReset().mockReturnValue(true);
  live.submitPaste.mockReset().mockReturnValue(delivered);
  const error = vi.fn();
  toastBus.handler = { push: vi.fn(), error, info: vi.fn(), openLink: vi.fn() };
  render(<LiveTerminalView readOnly={false} session={makeSession({ id: sessionId })} />);
  fireEvent.click(await screen.findByRole("button", { name: "Compose" }));
  const text = screen.getByLabelText<HTMLTextAreaElement>("Message");
  fireEvent.input(text, { target: { value: "ship it" } });
  fireEvent.click(screen.getByRole("button", { name: "Send" }));
  return { error, text };
}

describe("LiveTerminalView compose", () => {
  it("sends the draft as a submitting paste and leaves the terminal input unfocused", async () => {
    const { error } = await openCompose("compose-ok", true);
    expect(live.submitPaste).toHaveBeenCalledWith("ship it", true);
    expect(screen.queryByRole("dialog", { name: "Compose" })).toBeNull();
    expect(document.activeElement).toBe(document.body);
    expect(error).not.toHaveBeenCalled();
  });

  it("stops the hidden input shadowing text typed before the compose send", async () => {
    live.submitPaste.mockReset().mockReturnValue(true);
    render(<LiveTerminalView readOnly={false} session={makeSession({ id: "compose-shadow" })} />);
    const input = await screen.findByLabelText<HTMLTextAreaElement>("Live terminal input");
    input.value = `${HIDDEN_INPUT_SENTINEL}abc`;
    fireEvent.click(screen.getByRole("button", { name: "Compose" }));
    fireEvent.input(screen.getByLabelText("Message"), { target: { value: "ship it" } });
    fireEvent.click(screen.getByRole("button", { name: "Send" }));
    expect(input.value).toBe(HIDDEN_INPUT_SENTINEL);
  });

  it("holds a not-sent strip for an undelivered paste and keeps the sheet and draft", async () => {
    live.state.isOwner = false;
    const { error, text } = await openCompose("compose-refused", false);
    expect(screen.getByRole("status").textContent).toBe("Not sent. Take control to type.");
    expect(error).not.toHaveBeenCalled();
    expect(screen.getByRole("dialog", { name: "Compose" })).toBeTruthy();
    expect(text.value).toBe("ship it");
  });

  it("keeps the sheet and draft when the socket drops before Send, queueing nothing", async () => {
    live.sendPaste.mockReset().mockReturnValue(true);
    live.submitPaste.mockReset().mockReturnValue(false);
    const view = () => <LiveTerminalView readOnly={false} session={makeSession({ id: "compose-offline" })} />;
    const { rerender } = render(view());
    fireEvent.click(await screen.findByRole("button", { name: "Compose" }));
    const text = screen.getByLabelText<HTMLTextAreaElement>("Message");
    fireEvent.input(text, { target: { value: "ship it" } });
    live.state.connected = false;
    rerender(view());
    fireEvent.click(screen.getByRole("button", { name: "Send" }));
    expect(live.sendPaste).not.toHaveBeenCalled();
    expect(screen.getByRole("status").textContent).toBe("Not sent: terminal not connected.");
    expect(screen.getByRole("dialog", { name: "Compose" })).toBeTruthy();
    expect(text.value).toBe("ship it");
  });

  it("says inside the open sheet why Send did nothing, past the strip's hold", async () => {
    live.submitPaste.mockReset().mockReturnValue(false);
    const view = () => <LiveTerminalView readOnly={false} session={makeSession({ id: "compose-why" })} />;
    const { rerender } = render(view());
    fireEvent.click(await screen.findByRole("button", { name: "Compose" }));
    fireEvent.input(screen.getByLabelText("Message"), { target: { value: "ship it" } });
    live.state.connected = false;
    rerender(view());
    vi.useFakeTimers();
    try {
      fireEvent.click(screen.getByRole("button", { name: "Send" }));
      act(() => vi.advanceTimersByTime(BLOCKED_HOLD_MS * 2));
      const sheet = screen.getByRole("dialog", { name: "Compose" });
      expect(within(sheet).getByRole("alert").textContent).toBe("Not sent: terminal not connected.");
    } finally {
      vi.useRealTimers();
    }
  });

  it("keeps the sheet and draft while ownership is pending, and says it is still connecting", async () => {
    live.state.ownerKnown = false;
    live.state.isOwner = false;
    const { text } = await openCompose("compose-pending", false);
    expect(live.sendPaste).not.toHaveBeenCalled();
    const sheet = screen.getByRole("dialog", { name: "Compose" });
    expect(within(sheet).getByRole("alert").textContent).toBe("Not sent: still connecting.");
    expect(text.value).toBe("ship it");
  });
});
