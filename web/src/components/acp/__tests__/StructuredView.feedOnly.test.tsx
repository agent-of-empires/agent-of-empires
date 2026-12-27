// @vitest-environment jsdom

import { describe, expect, it, vi } from "vitest";
import { render, screen } from "@testing-library/react";

import { emptyAcpState } from "../../../lib/acpTypes";

vi.mock("../../../hooks/useAcpSession", () => ({
  useAcpSession: () => ({
    state: emptyAcpState(),
    status: "open",
    hasEverOpened: true,
    replayedWhileDown: false,
    snapshotSeen: true,
    reconnecting: false,
    retryCount: 0,
    maxRetries: 3,
    manualReconnect: () => {},
    resolveApproval: async () => {},
    resolveElicitation: async () => {},
    sendPrompt: async () => {},
    retryRejectedPrompt: async () => {},
    pendingAttachments: [],
    setPendingAttachments: () => {},
    clearSentAttachments: () => {},
    forceEndTurn: async () => {},
    cancelSubagent: () => {},
    lastActivityRef: { current: 0 },
    dismissError: () => {},
    dismissSessionNotice: () => {},
    dismissModeSwitchFailed: () => {},
    dismissConfigOptionSwitchFailed: () => {},
    dismissPrimer: () => {},
    dismissCompactionReminder: () => {},
    removeQueuedPrompt: () => {},
    editQueuedPrompt: () => {},
    clearQueue: () => {},
    sendQueuedNow: () => {},
    canSendQueuedNow: false,
    sendNowInterruptsTurn: false,
    stopTurn: () => {},
    setConfigOption: async () => {},
    canLoadEarlierHistory: false,
    loadEarlierHistory: () => {},
    loadingEarlierHistory: false,
    loadOlder: async () => {},
    hasMoreOlder: false,
  }),
}));

import { StructuredView } from "../StructuredView";

const baseProps = {
  sessionId: "s1",
  acpWorkerState: "absent" as const,
  tool: "claude",
  acpAgent: "claude",
  acpProvider: null,
  archivedAt: null,
  snoozedUntil: null,
  trashedAt: null,
  recreateContainer: { block: null, title: "t" },
};

describe("StructuredView feed-only surface", () => {
  it("draws a pane's fed transcript without a composer or worker chrome", () => {
    render(<StructuredView {...baseProps} feedOnly startedBefore />);
    const viewport = screen.getByTestId("acp-viewport");
    expect(viewport).toBeDefined();
    expect(screen.queryByTestId("composer-footer")).toBeNull();
    // The feed copy, not the worker's "start the agent" or "not running" panels.
    expect(screen.getByTestId("acp-empty-fed")).toBeDefined();
    expect(screen.queryByTestId("acp-empty-not-running")).toBeNull();
    // No composer means the transcript is where the palette hands focus back.
    expect(viewport.getAttribute("data-focus-fallback")).toBe("transcript");
  });

  it("leaves the worker's own surface as the focus destination", () => {
    render(<StructuredView {...baseProps} />);
    expect(screen.getByTestId("acp-viewport").getAttribute("data-focus-fallback")).toBeNull();
  });

  it("keeps the composer on the worker's own surface", () => {
    render(<StructuredView {...baseProps} acpWorkerState="running" />);
    expect(screen.getByTestId("composer-footer")).toBeDefined();
  });

  it("hands a pane approval the server's read-only state, not just the row's", () => {
    render(
      <StructuredView
        {...baseProps}
        feedOnly
        serverReadOnly
        startedBefore
        paneApprovals={[{ nonce: "pane-abc", tool_name: "Allow edit?", target: "", destructive: false, choice: false }]}
      />,
    );
    expect((screen.getByRole("button", { name: /Allow/ }) as HTMLButtonElement).disabled).toBe(true);
    expect(screen.getByText("The server is read-only.")).toBeTruthy();
  });

  it("keeps a worker row's pending approval off the pane card", () => {
    // The row carries the worker's own approvals, choices included, and the control
    // stream's cards answer them with their labeled options.
    for (const choice of [false, true]) {
      const { unmount } = render(
        <StructuredView
          {...baseProps}
          paneApprovals={[{ nonce: "w-abc", tool_name: "Allow edit?", target: "", destructive: false, choice }]}
        />,
      );
      expect(screen.queryByTestId("pane-approval")).toBeNull();
      unmount();
    }
  });

  it("hands focus on when a poll removes the last pane card", () => {
    const approval = { nonce: "pane-abc", tool_name: "Allow edit?", target: "", destructive: false, choice: false };
    const { rerender } = render(<StructuredView {...baseProps} feedOnly paneApprovals={[approval]} />);

    const allow = screen.getByRole("button", { name: /Allow/ });
    allow.focus();
    expect(document.activeElement).toBe(allow);
    rerender(<StructuredView {...baseProps} feedOnly paneApprovals={[]} />);

    expect(document.activeElement).toBe(screen.getByTestId("acp-viewport"));
  });
});
