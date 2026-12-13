// @vitest-environment jsdom

import type { RefObject } from "react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { LiveTerminalView } from "../LiveTerminalView";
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
  submitPaste: vi.fn<(text: string) => boolean>(() => true),
}));

vi.mock("../../hooks/useLiveTerminal", () => ({
  useLiveTerminal: () => ({ ...live, maxRetries: 5, manualReconnect: vi.fn(), claim: vi.fn() }),
}));
vi.mock("../../hooks/useIsCoarsePointer", () => ({ useIsCoarsePointer: () => false }));
vi.mock("../../hooks/useMobileKeyboard", () => ({
  useMobileKeyboard: () => ({ keyboardHeight: 0, keyboardOpen: false }),
}));
vi.mock("../../lib/api", () => ({
  ensureSession: async () => ({ ok: true, message: null }),
  ensureTerminal: async () => ({ ok: true, message: null }),
  pasteImage: vi.fn(),
}));
vi.mock("../MobileLiveTerminal", () => ({
  MobileLiveTerminal: ({ inputRef }: { inputRef: RefObject<HTMLTextAreaElement | null> }) => (
    <textarea aria-label="Live terminal input" ref={inputRef} />
  ),
}));

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
  window.localStorage.clear();
});

type Surface = "agent" | "paired-host" | "paired-container";

describe("LiveTerminalView desktop paired Compose", () => {
  it.each<[Surface, boolean, boolean]>([
    ["paired-host", false, true],
    ["paired-container", false, true],
    ["paired-host", true, false],
    ["agent", false, false],
  ])("%s, read-only %s, offers the footer Compose: %s", async (surface, readOnly, shown) => {
    render(<LiveTerminalView readOnly={readOnly} session={makeSession({ id: "c" })} surface={surface} />);
    await screen.findByLabelText("Live terminal input");
    expect(!!screen.queryByRole("button", { name: "Compose" })).toBe(shown);
  });

  it("completes from the Session's workspace files and pastes only on Send", async () => {
    let respond!: (response: Response) => void;
    const response = new Promise<Response>((resolve) => {
      respond = resolve;
    });
    const fetch = vi.fn<typeof globalThis.fetch>(() => response);
    vi.stubGlobal("fetch", fetch);
    live.submitPaste.mockClear();
    live.sendData.mockClear();
    render(<LiveTerminalView readOnly={false} session={makeSession({ id: "shell" })} surface="paired-host" />);
    fireEvent.click(await screen.findByRole("button", { name: "Compose" }));
    await vi.waitFor(() => expect(fetch).toHaveBeenCalledWith("/api/sessions/shell/acp/files"));
    const body = Response.json({ files: ["src/main.rs"] });
    const json = vi.spyOn(body, "json");
    // Awaiting the view's own json() promise inside act runs its continuation first, then commits.
    await act(async () => {
      respond(body);
      await vi.waitFor(() => expect(json).toHaveBeenCalled());
      await json.mock.results[0].value;
    });
    const text = screen.getByLabelText<HTMLTextAreaElement>("Message");
    fireEvent.input(text, { target: { value: "cat src/m" } });
    expect(screen.getByText("Tab completes commands, git and files. Nothing runs until Send.")).toBeTruthy();
    expect(fireEvent.keyDown(text, { key: "Tab" }), "Tab taken").toBe(false);
    expect(text.value).toBe("cat src/main.rs ");
    expect(live.submitPaste).not.toHaveBeenCalled();
    expect(live.sendData).not.toHaveBeenCalled();

    fireEvent.click(screen.getByRole("button", { name: "Send" }));
    expect(live.submitPaste.mock.calls).toEqual([["cat src/main.rs "]]);
  });
});
