// @vitest-environment jsdom
// The sidebar system-health strip: the compact readout and its polling.

import { afterEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, render, screen } from "@testing-library/react";

import { SidebarSystemHealth, SystemHealthStrip } from "../SystemHealthStrip";
import { SystemHealthEnabledContext } from "../../lib/systemHealth";
import { type SystemHealth, fetchSystemHealth } from "../../lib/api";

vi.mock("../../lib/api", () => ({ fetchSystemHealth: vi.fn() }));

function health(overrides: Partial<SystemHealth> = {}): SystemHealth {
  return {
    status: "ok",
    cpu_fraction: 0.42,
    memory_used_bytes: 8 * 1024 ** 3,
    memory_total_bytes: 32 * 1024 ** 3,
    load_average: [1.5, 1.25, 0.5],
    swap_used_bytes: 0,
    swap_total_bytes: 0,
    agent_count: 2,
    proc_count: 7,
    agents: [],
    ...overrides,
  };
}

afterEach(() => {
  cleanup();
  vi.useRealTimers();
});

function Strip({ health: value }: { health: SystemHealth }) {
  return <SystemHealthStrip health={value} expanded={false} onToggle={() => {}} />;
}

describe("SystemHealthStrip", () => {
  it("reports CPU, memory and counts, bands memory by status, and hides the detail until opened", () => {
    render(<Strip health={health()} />);

    expect(screen.getByText("CPU 42%")).toBeTruthy();
    expect(screen.getByText("Mem 25%")).toBeTruthy();
    expect(screen.getByText("2 agents · 7 procs")).toBeTruthy();
    expect(screen.queryByTestId("system-health-detail")).toBeNull();
    cleanup();

    const cases: Array<[SystemHealth["status"], string]> = [
      ["ok", "text-status-running"],
      ["warn", "text-status-warning-text"],
      ["critical", "text-status-error"],
    ];
    for (const [status, expected] of cases) {
      const { unmount } = render(<Strip health={health({ status })} />);
      expect(screen.getByText(/^Mem /).classList.contains(expected)).toBe(true);
      unmount();
    }

    // Unknown figures read as ? rather than zero.
    render(<Strip health={health({ cpu_fraction: null, memory_total_bytes: 0 })} />);
    expect(screen.getByText("CPU ?")).toBeTruthy();
    expect(screen.getByText("Mem ?")).toBeTruthy();
  });

  it("does not stack requests when a sample outlives the gap", async () => {
    // A slow daemon must not leave a queue of samples behind it: the next
    // request is scheduled from when the last one settles, not on a clock.
    vi.useFakeTimers();
    const mockFetch = vi.mocked(fetchSystemHealth);
    let settle: (value: SystemHealth) => void = () => {};
    mockFetch.mockImplementation(() => new Promise<SystemHealth>((resolve) => (settle = resolve)));

    render(
      <SystemHealthEnabledContext.Provider value={true}>
        <SidebarSystemHealth />
      </SystemHealthEnabledContext.Provider>,
    );
    await act(async () => {
      await vi.advanceTimersByTimeAsync(0);
    });
    expect(mockFetch.mock.calls.length).toBe(1);

    await act(async () => {
      await vi.advanceTimersByTimeAsync(60000);
    });
    expect(mockFetch.mock.calls.length).toBe(1);

    await act(async () => {
      settle(health());
      await vi.advanceTimersByTimeAsync(0);
    });
    expect(mockFetch.mock.calls.length).toBe(1);
  });
});
