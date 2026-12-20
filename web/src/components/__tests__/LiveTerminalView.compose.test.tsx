// @vitest-environment jsdom

import type { RefObject } from "react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { LiveTerminalView } from "../LiveTerminalView";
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
  submitPaste: vi.fn<(text: string) => boolean>(),
}));

vi.mock("../../hooks/useLiveTerminal", () => ({
  useLiveTerminal: () => ({ ...live, maxRetries: 5, manualReconnect: vi.fn(), claim: vi.fn() }),
}));
vi.mock("../../hooks/useIsCoarsePointer", () => ({ useIsCoarsePointer: () => true }));
vi.mock("../../hooks/useMobileKeyboard", () => ({
  useMobileKeyboard: () => ({ keyboardHeight: 0, keyboardOpen: false }),
}));
vi.mock("../../lib/api", () => ({
  fetchSpeech: async () => null,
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
  window.localStorage.clear();
  toastBus.handler = null;
  live.state.isOwner = true;
  live.state.ownerKnown = true;
  live.state.connected = true;
});

describe("LiveTerminalView compose", () => {
  it("keeps one draft per Session terminal: another Session's is empty, and each comes back on return and after a reload", async () => {
    const view = (id: string) => <LiveTerminalView readOnly={false} session={makeSession({ id })} />;
    const message = () => screen.getByLabelText<HTMLTextAreaElement>("Message");
    const minimize = () => fireEvent.click(screen.getByRole("button", { name: "Minimize. Your draft is kept" }));
    const saved = "Compose, draft saved. Tap to continue";
    const { rerender, unmount } = render(view("draft-a"));
    fireEvent.click(await screen.findByRole("button", { name: "Compose" }));
    fireEvent.input(message(), { target: { value: "for A" } });
    minimize();

    rerender(view("draft-b"));
    fireEvent.click(await screen.findByRole("button", { name: "Compose" }));
    expect(message().value, "Session B").toBe("");
    minimize();

    rerender(view("draft-a"));
    fireEvent.click(await screen.findByRole("button", { name: saved }));
    expect(message().value, "back on A").toBe("for A");
    minimize();
    unmount();

    render(view("draft-a"));
    fireEvent.click(await screen.findByRole("button", { name: saved }));
    expect(message().value, "after a reload").toBe("for A");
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
    expect(live.submitPaste).toHaveBeenCalledExactlyOnceWith("ship it");
    expect(live.sendPaste).not.toHaveBeenCalled();
    expect(screen.getByRole("alert").textContent).toBe("Not sent: terminal not connected.");
    expect(screen.getByRole("dialog", { name: /^Compose a message/ })).toBeTruthy();
    expect(text.value).toBe("ship it");
  });
});
