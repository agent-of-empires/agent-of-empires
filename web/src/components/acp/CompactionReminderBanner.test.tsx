// @vitest-environment jsdom

import { describe, expect, it, vi } from "vitest";
import { render, screen } from "@testing-library/react";

import { CompactionReminderBanner } from "./CompactionReminderBanner";
import { AcpPrefsProvider, type AcpPrefs } from "../../lib/acpPrefs";
import { type AcpState, type SessionUsage } from "../../lib/acpTypes";

const COMPACT_COMMAND = { name: "compact", description: "compact the conversation", accepts_input: false };

type GateState = Pick<AcpState, "sessionUsage" | "compacting" | "compactionReminderDismissed" | "availableCommands">;

function usage(used: number, size: number): SessionUsage {
  return { used, size, cost: null };
}

function gateState(over: Partial<GateState> = {}): GateState {
  return {
    sessionUsage: usage(160_000, 200_000),
    compacting: false,
    compactionReminderDismissed: null,
    availableCommands: [COMPACT_COMMAND],
    ...over,
  };
}

function prefs(over: Partial<AcpPrefs> = {}): AcpPrefs {
  return {
    showToolDurations: true,
    wrapToolOutput: false,
    replayEvents: 0,
    compactionReminder: true,
    compactionReminderPercent: 80,
    ...over,
  };
}

function renderBanner(state: GateState, p: AcpPrefs, onCompact = vi.fn(), onDismiss = vi.fn()) {
  render(
    <AcpPrefsProvider value={p}>
      <CompactionReminderBanner state={state} onCompact={onCompact} onDismiss={onDismiss} />
    </AcpPrefsProvider>,
  );
  return { onCompact, onDismiss };
}

describe("CompactionReminderBanner", () => {
  it("reports the percentage, sends /compact rather than prefilling, and dismisses on the close control", () => {
    const { onCompact, onDismiss } = renderBanner(gateState({ sessionUsage: usage(170_000, 200_000) }), prefs());
    expect(screen.getByTestId("compaction-reminder").textContent).toContain("85%");
    screen.getByRole("button", { name: "Compact now" }).click();
    expect(onCompact).toHaveBeenCalledTimes(1);
    expect(onDismiss).not.toHaveBeenCalled();
    screen.getByRole("button", { name: "Dismiss compaction reminder" }).click();
    expect(onDismiss).toHaveBeenCalledTimes(1);
  });
});
