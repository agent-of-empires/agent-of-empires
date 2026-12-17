// @vitest-environment jsdom

import { afterEach, describe, expect, it, vi } from "vitest";
import { act, render, screen, waitFor } from "@testing-library/react";

import type { SessionResponse } from "../../lib/types";
import { makeSession as baseSession } from "./fixtures";

// ── Mock the chain of dependencies the component pulls in so the render stops at the early-return without trying
// to mount a real terminal or open a WebSocket.

const ensureSession = vi.fn(async () => ({ ok: true }));
const ensureTerminal = vi.fn(async () => ({ ok: true }));
const mockedContainerRef = { current: null } as const;
const mockedTermRef = { current: null } as const;
const mockedManualReconnect = vi.fn();
const mockedSendData = vi.fn();
const mockedActivate = vi.fn();
const mockedExitScrollback = vi.fn();
const mockedCtrlActiveRef = { current: false };
const mockedClearCtrlRef = { current: null };
vi.mock("../../lib/api", () => ({
  ensureSession: (id: string, signal?: AbortSignal) => ensureSession(id, signal),
  ensureTerminal: (id: string, index?: number, container?: boolean) => ensureTerminal(id, index, container),
  isStartRefusal: (code?: string) => code === "session_archived" || code === "session_trashed",
  updateSettings: vi.fn(),
}));

// The full hook is exercised by useTerminal.lifecycle.test.ts and the Playwright suites.
vi.mock("../../hooks/useTerminal", () => ({
  useTerminal: () => ({
    containerRef: mockedContainerRef,
    termRef: mockedTermRef,
    state: {
      connected: false,
      reconnecting: false,
      retryCount: 0,
      isPrimary: true,
      isInScrollback: false,
    },
    manualReconnect: mockedManualReconnect,
    sendData: mockedSendData,
    activate: mockedActivate,
    exitScrollback: mockedExitScrollback,
    ctrlActiveRef: mockedCtrlActiveRef,
    clearCtrlRef: mockedClearCtrlRef,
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

import { TerminalView } from "../TerminalView";

const makeSession = (overrides: Partial<SessionResponse> = {}) =>
  baseSession({ id: "sess-1", title: "test-session", project_path: "/tmp/test", status: "Running", ...overrides });

afterEach(() => {
  ensureSession.mockReset();
  ensureSession.mockImplementation(async () => ({ ok: true }));
  mockedManualReconnect.mockReset();
  mockedSendData.mockReset();
  mockedActivate.mockReset();
  mockedExitScrollback.mockReset();
  mockedCtrlActiveRef.current = false;
  mockedClearCtrlRef.current = null;
});

describe("TerminalView early-return states", () => {
  it("observes an archived terminal without Ensure and admits a writable one after unarchiving", async () => {
    const { rerender } = render(
      <TerminalView readOnly={false} session={makeSession({ archived_at: "2026-01-01T00:00:00Z" })} />,
    );
    expect(await screen.findByText("This Session is archived.")).toBeTruthy();
    expect(ensureSession).not.toHaveBeenCalled();
    rerender(<TerminalView readOnly={false} session={makeSession({ archived_at: null })} />);
    await waitFor(() => expect(ensureSession).toHaveBeenCalledTimes(1));
    expect(screen.queryByText("This Session is archived.")).toBeNull();
  });

  it("shows why the initial prompt was not sent", async () => {
    render(
      <TerminalView
        readOnly={false}
        session={makeSession({ initial_prompt_error: "the agent was not ready within 60s" })}
      />,
    );
    await waitFor(() => {
      expect(screen.getByRole("alert").textContent).toBe("Initial prompt not sent: the agent was not ready within 60s");
    });
  });

  it("re-runs ensureSession when Retry is clicked", async () => {
    ensureSession.mockResolvedValueOnce({ ok: false, message: "first fail" });
    const { container } = render(<TerminalView readOnly={false} session={makeSession()} />);
    await waitFor(() => {
      expect(screen.getByText("first fail")).toBeDefined();
    });
    expect(screen.getByRole("button", { name: /retry/i })).toBeDefined();
    ensureSession.mockResolvedValueOnce({ ok: false, message: "second fail" });
    // The error branch only ever renders one button.
    const retry = container.querySelector("button");
    if (!retry) throw new Error("no retry button rendered");
    await act(async () => {
      retry.click();
    });
    await waitFor(() => {
      expect(screen.getByText("second fail")).toBeDefined();
    });
    // First call (mount), second call (retry).
    expect(ensureSession).toHaveBeenCalledTimes(2);
  });
});
