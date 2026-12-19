// @vitest-environment jsdom

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, renderHook } from "@testing-library/react";

import { useAboutWatch } from "../useAboutWatch";
import * as api from "../../lib/api";
import type { ReplacedBinaryStatus, ServerAbout } from "../../lib/api";

function reportWith(overrides: Partial<ReplacedBinaryStatus> = {}): ReplacedBinaryStatus {
  return {
    report_id: 7,
    app_version: "1.23.0",
    build_version: "1.23.0-new",
    schema_version: 3,
    daemon_build_version: "1.22.1-old",
    daemon_schema_version: 3,
    can_restart: true,
    restarting: false,
    restart_failure: null,
    ...overrides,
  };
}

function aboutWith(replaced: ReplacedBinaryStatus | null, overrides: Partial<ServerAbout> = {}): ServerAbout {
  return {
    version: "1.22.1",
    read_only: false,
    cityhall_mode: false,
    replaced_binary: replaced,
    ...overrides,
  } as ServerAbout;
}

async function advance(ms: number) {
  await act(async () => {
    await vi.advanceTimersByTimeAsync(ms);
  });
}

describe("useAboutWatch re-reads", () => {
  beforeEach(() => {
    vi.useFakeTimers();
  });

  afterEach(() => {
    vi.useRealTimers();
    vi.restoreAllMocks();
  });

  it("shows a report that arrives after mount within 60 s, and keeps it through a failed read", async () => {
    const fetchAbout = vi
      .spyOn(api, "fetchAbout")
      .mockResolvedValueOnce(aboutWith(null))
      .mockResolvedValueOnce(aboutWith(reportWith()))
      .mockResolvedValue(null);
    const { result } = renderHook(() => useAboutWatch());
    await advance(0);
    expect(result.current.replaced).toBeNull();

    await advance(59_999);
    expect(fetchAbout).toHaveBeenCalledTimes(1);
    await advance(1);
    expect(result.current.replaced?.status.report_id).toBe(7);
    expect(result.current.replaced?.daemonVersion).toBe("1.22.1");
    expect(result.current.replaced?.restartable).toBe(true);

    await advance(60_000);
    expect(fetchAbout).toHaveBeenCalledTimes(3);
    expect(result.current.replaced?.status.report_id).toBe(7);
  });

  it("reads every 2 s while the Daemon is restarting, and is not restartable when read-only", async () => {
    const fetchAbout = vi
      .spyOn(api, "fetchAbout")
      .mockResolvedValue(aboutWith(reportWith({ restarting: true }), { read_only: true }));
    const { result } = renderHook(() => useAboutWatch());
    await advance(0);
    expect(fetchAbout).toHaveBeenCalledTimes(1);
    expect(result.current.replaced?.restartable).toBe(false);

    await advance(1_999);
    expect(fetchAbout).toHaveBeenCalledTimes(1);
    await advance(1);
    expect(fetchAbout).toHaveBeenCalledTimes(2);
  });
});
