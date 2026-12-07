// @vitest-environment jsdom

import { afterEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, render } from "@testing-library/react";
import { LiveTerminalView } from "../LiveTerminalView";
import { dispatchTerminalKeys } from "../../lib/terminalKeys";
import { makeSession } from "./fixtures";

// Each socket's sends, by the Session id it was opened for.
const sent = vi.hoisted(() => [] as { sessionId: string | null; data: string }[]);
// The socket every view sees; a test changes it, then re-renders.
const link = vi.hoisted(() => ({ connected: true, ownerKnown: true, isOwner: true }));

vi.mock("../../hooks/useLiveTerminal", () => ({
  useLiveTerminal: (sessionId: string | null) => ({
    state: {
      connected: link.connected,
      reconnecting: false,
      retryCount: 0,
      frame: null,
      reading: false,
      isOwner: link.isOwner,
      ownerKnown: link.ownerKnown,
      transport: null,
      stats: { frames: 0, patches: 0, wireBytes: 0, resyncs: 0 },
    },
    sendData: vi.fn(() => true),
    sendKeysNow: (data: string) =>
      link.connected && link.ownerKnown && link.isOwner ? (sent.push({ sessionId, data }), true) : false,
    sendPaste: vi.fn(),
    maxRetries: 5,
    manualReconnect: vi.fn(),
    claim: vi.fn(),
  }),
}));
vi.mock("../../hooks/useIsCoarsePointer", () => ({ useIsCoarsePointer: () => false }));
vi.mock("../../hooks/useMobileKeyboard", () => ({
  useMobileKeyboard: () => ({ keyboardHeight: 0, keyboardOpen: false }),
}));
vi.mock("../../lib/api", () => ({
  ensureSession: async () => ({ ok: true, message: null }),
  ensureTerminal: async () => ({ ok: true }),
  isStartRefusal: () => false,
  pasteImage: vi.fn(),
}));
vi.mock("../MobileLiveTerminal", () => ({ MobileLiveTerminal: () => null }));

afterEach(() => {
  cleanup();
  sent.length = 0;
  Object.assign(link, { connected: true, ownerKnown: true, isOwner: true });
});

describe("keys a menu sends to a Session's agent terminal", () => {
  it("reach only the agent terminal of the named Session", async () => {
    render(
      <>
        <LiveTerminalView readOnly={false} session={makeSession({ id: "a" })} />
        <LiveTerminalView readOnly={false} session={makeSession({ id: "b" })} />
        <LiveTerminalView readOnly={false} session={makeSession({ id: "a" })} surface="paired-host" />
      </>,
    );
    await act(async () => {});
    let note: string | undefined = "unset";
    act(() => void (note = dispatchTerminalKeys("a", "\x1b[Z")));
    expect(note).toBeUndefined();
    expect(sent).toEqual([{ sessionId: "a", data: "\x1b[Z" }]);
  });

  it("aren't sent while the socket is down, say why, and send nothing once it reconnects", async () => {
    link.connected = false;
    link.ownerKnown = false;
    const session = makeSession({ id: "a" });
    const { rerender } = render(<LiveTerminalView readOnly={false} session={session} />);
    await act(async () => {});
    let note: string | undefined;
    act(() => void (note = dispatchTerminalKeys("a", "\x1b[Z")));
    expect(note).toBe("Not sent: the terminal isn't connected");
    act(() => void dispatchTerminalKeys("a", "\x1b[Z"));
    Object.assign(link, { connected: true, ownerKnown: true, isOwner: true });
    rerender(<LiveTerminalView readOnly={false} session={{ ...session }} />);
    await act(async () => {});
    expect(sent).toEqual([]);
  });

  it("say another window has control when this one doesn't own the terminal", async () => {
    link.isOwner = false;
    render(<LiveTerminalView readOnly={false} session={makeSession({ id: "a" })} />);
    await act(async () => {});
    let note: string | undefined;
    act(() => void (note = dispatchTerminalKeys("a", "\x1b[Z")));
    expect(note).toBe("Not sent: another window has control");
    expect(sent).toEqual([]);
  });

  it("send nothing, and say so, with no terminal mounted", () => {
    expect(dispatchTerminalKeys("a", "\x1b[Z")).toBe("Not sent: the agent's terminal isn't open");
    expect(sent).toEqual([]);
  });
});
