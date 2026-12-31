// @vitest-environment jsdom

import { afterEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, render, renderHook, screen } from "@testing-library/react";

import { makeSession as baseSession } from "./fixtures";

const ensureTerminal = vi.fn();
vi.mock("../../lib/api", () => ({
  ensureSession: vi.fn(),
  ensureTerminal: (...args: unknown[]) => ensureTerminal(...args),
}));

vi.mock("../../hooks/useTerminal", () => ({
  useTerminal: () => ({
    containerRef: { current: null },
    termRef: { current: null },
    state: {
      connected: false,
      reconnecting: false,
      retryCount: 0,
      isPrimary: true,
      isInScrollback: false,
    },
    manualReconnect: vi.fn(),
    sendData: vi.fn(),
    activate: vi.fn(),
    exitScrollback: vi.fn(),
    ctrlActiveRef: { current: false },
    clearCtrlRef: { current: null },
    maxRetries: 7,
  }),
}));

vi.mock("../../hooks/useMobileKeyboard", () => ({
  useMobileKeyboard: () => ({
    isMobile: false,
    keyboardOpen: false,
    keyboardHeight: 0,
    keyboardOcclusion: 0,
    stableViewportHeight: 0,
  }),
}));

import { PairedShellPane } from "../PairedTerminal";
import { usePairedShellModes } from "../../hooks/usePairedShellModes";

const makeSession = () =>
  baseSession({ id: "sess-rp-1", title: "rp-test", project_path: "/tmp/test", status: "Running" });

afterEach(() => {
  ensureTerminal.mockReset();
  cleanup();
});

describe("PairedShellPane", () => {
  it("sends no ensure for a trashed session and says to restore it", () => {
    const onRestoreTrashed = vi.fn();
    render(
      <PairedShellPane
        readOnly={false}
        session={{ ...makeSession(), trashed_at: "2026-01-01T00:00:00Z" }}
        onRestoreTrashed={onRestoreTrashed}
      />,
    );
    expect(screen.getByTestId("acp-trashed-banner-sess-rp-1")).toBeDefined();
    fireEvent.click(screen.getByRole("button", { name: "Restore" }));
    expect(onRestoreTrashed).toHaveBeenCalledWith("sess-rp-1");
    expect(ensureTerminal).not.toHaveBeenCalled();
  });

  it("hides Restore on a trashed session when the daemon is read-only", () => {
    render(
      <PairedShellPane
        readOnly={true}
        session={{ ...makeSession(), trashed_at: "2026-01-01T00:00:00Z" }}
        onRestoreTrashed={vi.fn()}
      />,
    );
    expect(screen.getByTestId("acp-trashed-banner-sess-rp-1")).toBeDefined();
    expect(screen.queryByRole("button", { name: "Restore" })).toBeNull();
  });

  it.each([
    [true, true],
    // A Session without a container never opens one, whatever its owner asked for.
    [false, false],
  ])(
    "opens the shell its owner picked: Container, sandboxed %s, opens a container shell: %s",
    (sandboxed, container) => {
      ensureTerminal.mockReturnValue(new Promise(() => {}));
      render(
        <PairedShellPane
          readOnly={false}
          session={{ ...makeSession(), is_sandboxed: sandboxed }}
          terminalIndex={2}
          mode="container"
        />,
      );
      expect(ensureTerminal).toHaveBeenLastCalledWith("sess-rp-1", 2, container, expect.any(AbortSignal));
    },
  );
});

describe("usePairedShellModes", () => {
  it("keeps each Session's and terminal's mode to itself", () => {
    const { result } = renderHook(() => usePairedShellModes());
    act(() => result.current.setMode("a", 0, "container"));
    expect(result.current.modeFor("a", 0)).toBe("container");
    expect(result.current.modeFor("b", 0)).toBe("host");
    expect(result.current.modeFor("a", 1)).toBe("host");
    expect(result.current.modeFor(null, 0)).toBe("host");
  });
});
