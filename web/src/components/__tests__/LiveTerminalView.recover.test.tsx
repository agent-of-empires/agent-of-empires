// @vitest-environment jsdom

import type { RefObject } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { LiveTerminalView } from "../LiveTerminalView";
import { LiveSlowNotice } from "../LiveSlowNotice";
import { makeSession } from "./fixtures";

const live = vi.hoisted(() => ({
  state: {
    connected: false,
    reconnecting: false,
    retryCount: 7,
    frame: null,
    reading: false,
    isOwner: false,
    ownerKnown: false,
    ownerKind: null,
    transport: null as "snapshot" | null,
    transportReason: null as string | null,
    paneDead: true,
    stats: { frames: 0, patches: 0, wireBytes: 0, resyncs: 0 },
  },
  ensureSession: vi.fn(async () => ({ ok: true, message: null })),
  manualReconnect: vi.fn(),
  reconnectAndClaim: vi.fn(),
}));

vi.mock("../../hooks/useLiveTerminal", () => ({
  useLiveTerminal: () => ({
    state: live.state,
    manualReconnect: live.manualReconnect,
    reconnectAndClaim: live.reconnectAndClaim,
    sendData: vi.fn(),
    sendPaste: vi.fn(),
    maxRetries: 7,
    claim: vi.fn(),
  }),
}));
vi.mock("../../hooks/useIsCoarsePointer", () => ({ useIsCoarsePointer: () => true }));
vi.mock("../../hooks/useMobileKeyboard", () => ({
  useMobileKeyboard: () => ({ keyboardHeight: 0, keyboardOpen: false }),
}));
vi.mock("../../lib/api", () => ({
  ensureSession: live.ensureSession,
  ensureTerminal: async () => ({ ok: true, message: null }),
  pasteImage: vi.fn(),
  isStartRefusal: () => false,
}));
vi.mock("../MobileLiveTerminal", () => ({
  MobileLiveTerminal: ({ inputRef }: { inputRef: RefObject<HTMLTextAreaElement | null> }) => (
    <textarea aria-label="Live terminal input" ref={inputRef} />
  ),
}));

beforeEach(() => {
  live.state.paneDead = true;
  live.state.connected = false;
  live.state.transport = null;
  live.state.transportReason = null;
  live.state.isOwner = false;
  live.state.ownerKnown = false;
  live.ensureSession.mockClear();
  live.manualReconnect.mockClear();
  live.reconnectAndClaim.mockClear();
  window.localStorage.clear();
});
afterEach(cleanup);

describe("LiveTerminalView slower-updates notice in the top bar", () => {
  // The notice lives in the Session's top bar, outside the pane, so it never resizes a terminal this tab sizes.
  const View = () => {
    const session = makeSession({ id: "piped", status: "Running" });
    return (
      <>
        <LiveTerminalView session={session} />
        <LiveSlowNotice sessionId={session.id} />
      </>
    );
  };
  const mountPiped = async () => {
    live.state.paneDead = false;
    live.state.connected = true;
    live.state.ownerKnown = true;
    live.state.isOwner = true;
    live.state.transportReason = "pipe_owned";
    render(<View />);
    await screen.findByRole("button", { name: "Dismiss slower updates notice" });
  };

  it("Reconnect redials with an explicit claim, not a wait for a free lock", async () => {
    await mountPiped();
    fireEvent.click(screen.getByRole("button", { name: "Reconnect" }));
    expect(live.reconnectAndClaim).toHaveBeenCalledTimes(1);
    expect(live.manualReconnect).not.toHaveBeenCalled();
  });
});

describe("LiveTerminalView after the agent exits", () => {
  it("keeps the launch generation when a retry socket opens during Starting then reports a dead pane", async () => {
    live.state.paneDead = false;
    const running = makeSession({ status: "Running", lifecycle_generation: 4 });
    const starting = makeSession({ status: "Starting", lifecycle_generation: 5 });
    const { rerender } = render(<LiveTerminalView session={running} readOnly={false} />);
    await screen.findByLabelText("Live terminal input");
    rerender(<LiveTerminalView session={starting} readOnly={false} />);
    live.state.connected = true;
    rerender(<LiveTerminalView session={starting} readOnly={false} />);
    live.state.connected = false;
    live.state.paneDead = true;
    rerender(<LiveTerminalView session={starting} readOnly={false} />);
    expect(live.manualReconnect).not.toHaveBeenCalled();
    rerender(<LiveTerminalView session={{ ...running, lifecycle_generation: 5 }} readOnly={false} />);
    expect(live.manualReconnect).toHaveBeenCalledTimes(1);
    expect(live.ensureSession).toHaveBeenCalledTimes(1);
  });

  it.each(["close first", "launch first", "launch into Idle"])(
    "redials once after an external restart (%s)",
    async (order) => {
      const original = makeSession({ status: "Running", lifecycle_generation: 4 });
      const launched = makeSession({
        status: order === "launch into Idle" ? "Idle" : "Running",
        lifecycle_generation: 5,
      });
      const view = (session: typeof original) => <LiveTerminalView session={session} readOnly={false} />;
      const setDead = (dead: boolean) => {
        live.state.connected = !dead;
        live.state.paneDead = dead;
      };
      setDead(false);
      const { rerender } = render(view(original));
      await screen.findByLabelText("Live terminal input");
      if (order !== "launch first") {
        setDead(true);
        rerender(view(original));
        rerender(view({ ...original, status: "Error" }));
        rerender(view(original));
        expect(live.manualReconnect).not.toHaveBeenCalled();
      }
      if (order !== "close first") {
        rerender(view({ ...original, status: "Starting" }));
        rerender(view(original));
      }
      rerender(
        view({ ...launched, lifecycle_reservation: { op: "launch", generation: 5, at: "2026-01-01T00:00:00Z" } }),
      );
      expect(live.manualReconnect).not.toHaveBeenCalled();
      rerender(view(launched));
      if (order === "launch first") {
        expect(live.manualReconnect).not.toHaveBeenCalled();
        setDead(true);
        rerender(view(launched));
      }
      expect(live.manualReconnect).toHaveBeenCalledTimes(1);
      setDead(false);
      rerender(view(launched));
      setDead(true);
      rerender(view(launched));
      expect(live.manualReconnect).toHaveBeenCalledTimes(1);
      expect(live.ensureSession).toHaveBeenCalledTimes(1);
    },
  );

  it("keeps the Start edge until the dead-pane close arrives", async () => {
    live.state.paneDead = false;
    live.state.connected = true;
    const { rerender } = render(
      <LiveTerminalView readOnly={false} session={makeSession({ id: "dead", status: "Stopped" })} />,
    );
    await waitFor(() => expect(live.ensureSession).toHaveBeenCalledTimes(1));
    rerender(<LiveTerminalView readOnly={false} session={makeSession({ id: "dead", status: "Running" })} />);
    expect(live.ensureSession).toHaveBeenCalledTimes(1);
    live.state.connected = false;
    live.state.paneDead = true;
    rerender(<LiveTerminalView readOnly={false} session={makeSession({ id: "dead", status: "Running" })} />);
    await waitFor(() => expect(live.ensureSession).toHaveBeenCalledTimes(2));
  });

  it("ignores a generation change and Idle to Running without a launch", async () => {
    live.state.paneDead = false;
    live.state.connected = true;
    live.state.transport = "snapshot";
    const { rerender } = render(
      <LiveTerminalView readOnly={false} session={makeSession({ id: "dead", status: "Idle" })} />,
    );
    await waitFor(() => expect(live.ensureSession).toHaveBeenCalledTimes(1));
    rerender(<LiveTerminalView readOnly={false} session={makeSession({ id: "dead", status: "Running" })} />);
    const auxiliary = makeSession({
      id: "dead",
      status: "Running",
      lifecycle_generation: 1,
      agent_pane: { state: "alive" },
    });
    rerender(<LiveTerminalView readOnly={false} session={auxiliary} />);
    live.state.connected = false;
    live.state.paneDead = true;
    rerender(<LiveTerminalView readOnly={false} session={auxiliary} />);
    await screen.findByRole("button", { name: "Restart" });
    expect(live.manualReconnect).not.toHaveBeenCalled();
    const running = makeSession({ id: "dead", status: "Running", lifecycle_generation: 2 });
    rerender(<LiveTerminalView readOnly={false} session={running} />);
    const paired = { ...running, lifecycle_generation: 3, agent_pane: { state: "alive" as const } };
    const reservation = { op: "launch" as const, generation: 3, at: "2026-01-01T00:00:00Z" };
    rerender(<LiveTerminalView readOnly={false} session={{ ...paired, lifecycle_reservation: reservation }} />);
    rerender(<LiveTerminalView readOnly={false} session={paired} />);
    expect(live.ensureSession).toHaveBeenCalledTimes(1);
    expect(live.manualReconnect).not.toHaveBeenCalled();
  });
});
