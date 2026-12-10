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
  it("draws a pane's fed transcript without a composer", () => {
    render(<StructuredView {...baseProps} feedOnly />);
    expect(screen.getByTestId("acp-viewport")).toBeDefined();
    expect(screen.queryByTestId("composer-footer")).toBeNull();
  });

  it("keeps the composer on the worker's own surface", () => {
    render(<StructuredView {...baseProps} acpWorkerState="running" />);
    expect(screen.getByTestId("composer-footer")).toBeDefined();
  });
});
