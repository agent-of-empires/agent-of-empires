// @vitest-environment jsdom
// The sidebar system-health strip: the compact readout.

import { afterEach, describe, expect, it } from "vitest";
import { cleanup, render, screen } from "@testing-library/react";

import { SystemHealthStrip } from "../SystemHealthStrip";
import type { SystemHealth } from "../../lib/api";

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

afterEach(cleanup);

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
      ["warn", "text-status-warning"],
      ["critical", "text-status-error"],
    ];
    for (const [status, expected] of cases) {
      const { unmount } = render(<Strip health={health({ status })} />);
      expect(screen.getByText(/^Mem /).className).toContain(expected);
      unmount();
    }

    // Unknown figures read as ? rather than zero.
    render(<Strip health={health({ cpu_fraction: null, memory_total_bytes: 0 })} />);
    expect(screen.getByText("CPU ?")).toBeTruthy();
    expect(screen.getByText("Mem ?")).toBeTruthy();
  });
});
