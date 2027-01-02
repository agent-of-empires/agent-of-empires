// @vitest-environment jsdom
// The sidebar system-health strip: the compact readout and its polling.

import { afterEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";

import { SidebarSystemHealth, SystemHealthStrip } from "../SystemHealthStrip";
import { COST_WINDOW_STORAGE_KEY, SystemHealthEnabledContext } from "../../lib/systemHealth";
import { type CostWindow, type SystemHealth, fetchSystemHealth } from "../../lib/api";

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
    cost_window: "7d",
    cost_totals: [],
    agents: [],
    ...overrides,
  };
}

afterEach(() => {
  cleanup();
  vi.useRealTimers();
  window.localStorage.clear();
});

function Strip({ health: value }: { health: SystemHealth }) {
  return (
    <SystemHealthStrip
      health={value}
      expanded={false}
      onToggle={() => {}}
      costWindow="7d"
      onCostWindowChange={() => {}}
    />
  );
}

function Expanded({
  health: value,
  costWindow = "7d",
  onCostWindowChange = () => {},
}: {
  health: SystemHealth;
  costWindow?: CostWindow;
  onCostWindowChange?: (window: CostWindow) => void;
}) {
  return (
    <SystemHealthStrip
      health={value}
      expanded
      onToggle={() => {}}
      costWindow={costWindow}
      onCostWindowChange={onCostWindowChange}
    />
  );
}

describe("SystemHealthStrip", () => {
  it("reports CPU, memory and counts, bands memory by status, and hides the detail until opened", () => {
    render(<Strip health={health()} />);

    expect(screen.getByText("CPU 42%")).toBeTruthy();
    expect(screen.getByText("Mem 25%")).toBeTruthy();
    expect(screen.getByText("2 agents · 7 procs")).toBeTruthy();
    expect(screen.queryByTestId("system-health-detail")).toBeNull();
    expect(screen.getByText("Cost ?/7d")).toBeTruthy();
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

  it("shows each agent's cost in the drill-down, and ? when none was reported", () => {
    render(
      <Expanded
        health={health({
          agents: [
            {
              id: "a",
              title: "one",
              cpu_fraction: 0.1,
              memory_bytes: 1024,
              procs: 1,
              sandboxed: false,
              usage: {
                tokens: { input: 10 },
                cost: { amount: 1.5, currency: "USD" },
                as_of: 1,
                source: "acp",
              },
            },
            {
              id: "b",
              title: "two",
              cpu_fraction: null,
              memory_bytes: null,
              procs: null,
              sandboxed: false,
            },
          ],
        })}
      />,
    );
    expect(screen.getByText("$1.50")).toBeTruthy();
    // The second row has no figures at all, so each unknown cell reads ?.
    expect(screen.getAllByText("?").length).toBe(4);
  });

  it("shows each currency total separately instead of picking one", () => {
    render(
      <Expanded
        health={health({
          agents: [
            {
              id: "a",
              title: "one",
              cpu_fraction: 0.1,
              memory_bytes: 1024,
              procs: 1,
              sandboxed: false,
              usage: {
                tokens: { input: 10 },
                cost: undefined,
                costs: [
                  { amount: 2, currency: "USD" },
                  { amount: 100, currency: "JPY" },
                ],
                as_of: 1,
                source: "acp",
              },
            },
          ],
        })}
      />,
    );
    expect(screen.getByText("$2.00, ¥100.00")).toBeTruthy();
  });

  it("shows aggregate cost next to memory and lets the user choose its window", () => {
    const onCostWindowChange = vi.fn();
    render(
      <Expanded
        health={health({
          cost_window: "24h",
          cost_totals: [
            { amount: 3.5, currency: "USD" },
            { amount: 100, currency: "JPY" },
          ],
        })}
        costWindow="24h"
        onCostWindowChange={onCostWindowChange}
      />,
    );
    expect(screen.getByText("Cost $3.50, ¥100.00/24h")).toBeTruthy();
    expect(screen.getByText("Cost")).toBeTruthy();
    expect(screen.getByText("$3.50, ¥100.00 (24h)")).toBeTruthy();
    const selected = screen.getByRole("button", { name: "24h" });
    expect(selected.getAttribute("aria-pressed")).toBe("true");
    expect(screen.getByRole("button", { name: "7d" }).getAttribute("aria-pressed")).toBe("false");
    fireEvent.click(screen.getByRole("button", { name: "30d" }));
    expect(onCostWindowChange).toHaveBeenCalledWith("30d");
  });

  it("persists the chosen cost window and requests it from the daemon", async () => {
    vi.useFakeTimers();
    const mockFetch = vi.mocked(fetchSystemHealth);
    mockFetch.mockReset();
    mockFetch.mockResolvedValue(health());
    render(
      <SystemHealthEnabledContext.Provider value={true}>
        <SidebarSystemHealth />
      </SystemHealthEnabledContext.Provider>,
    );
    await act(async () => {
      await vi.advanceTimersByTimeAsync(0);
    });
    expect(mockFetch).toHaveBeenLastCalledWith("7d");
    fireEvent.click(screen.getByTitle("System health"));
    await act(async () => {
      await vi.advanceTimersByTimeAsync(0);
    });
    fireEvent.click(screen.getByRole("button", { name: "30d" }));
    await act(async () => {
      await vi.advanceTimersByTimeAsync(0);
    });
    expect(window.localStorage.getItem(COST_WINDOW_STORAGE_KEY)).toBe("30d");
    expect(mockFetch).toHaveBeenLastCalledWith("30d");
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
