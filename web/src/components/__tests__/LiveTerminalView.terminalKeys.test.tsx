// @vitest-environment jsdom

import { afterEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, render } from "@testing-library/react";
import { LiveTerminalView } from "../LiveTerminalView";
import { dispatchTerminalKeys } from "../../lib/terminalKeys";
import { makeSession } from "./fixtures";

// Each socket's sends, by the Session id it was opened for.
const sent = vi.hoisted(() => [] as { sessionId: string | null; data: string }[]);

vi.mock("../../hooks/useLiveTerminal", () => ({
  useLiveTerminal: (sessionId: string | null) => ({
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
    sendData: (data: string) => (sent.push({ sessionId, data }), true),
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
    act(() => dispatchTerminalKeys("a", "\x1b[Z"));
    expect(sent).toEqual([{ sessionId: "a", data: "\x1b[Z" }]);
  });

  it("do nothing with no terminal mounted", () => {
    expect(() => dispatchTerminalKeys("a", "\x1b[Z")).not.toThrow();
    expect(sent).toEqual([]);
  });
});
