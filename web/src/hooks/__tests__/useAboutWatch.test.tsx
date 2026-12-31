// @vitest-environment jsdom

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, renderHook } from "@testing-library/react";

import { useAboutWatch } from "../useAboutWatch";
import * as api from "../../lib/api";
import { noteDaemonChanged, setServerDown } from "../../lib/connectionState";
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

  it.each([null, reportWith()])("does not commit an unchanged About poll (%j)", async (report) => {
    const fetchAbout = vi.spyOn(api, "fetchAbout").mockImplementation(async () => aboutWith(report && { ...report }));
    const { result } = renderHook(() => useAboutWatch());
    await advance(0);
    expect(result.current.replaced?.status ?? null).toEqual(report);
    const before = result.current;

    await advance(60_000);
    expect(fetchAbout).toHaveBeenCalledTimes(2);
    expect(result.current).toBe(before);
  });

  it("publishes changed restart details under the same report ID, then clears the report", async () => {
    const report = reportWith();
    const changed = reportWith({ restart_failure: "exec failed", can_restart: false });
    const latest = aboutWith(changed);
    vi.spyOn(api, "fetchAbout")
      .mockResolvedValueOnce(aboutWith(report))
      .mockResolvedValueOnce(latest)
      .mockResolvedValueOnce(aboutWith({ ...changed }, { version: "1.22.2", read_only: true }))
      .mockResolvedValueOnce(aboutWith(null));
    const { result } = renderHook(() => useAboutWatch());
    await advance(0);
    expect(result.current.replaced?.status).toBe(report);

    await act(async () => {
      expect(await result.current.refresh()).toBe(latest);
    });
    expect(result.current.replaced).toEqual({ status: changed, daemonVersion: "1.22.1", restartable: true });

    await advance(60_000);
    expect(result.current.replaced).toEqual({ status: changed, daemonVersion: "1.22.2", restartable: false });
    await advance(60_000);
    expect(result.current.replaced).toBeNull();
  });

  it("does not poll while the tab is hidden", async () => {
    vi.spyOn(document, "visibilityState", "get").mockReturnValue("hidden");
    const fetchAbout = vi.spyOn(api, "fetchAbout").mockResolvedValue(aboutWith(reportWith({ restarting: true })));
    renderHook(() => useAboutWatch());
    await advance(60_000);
    expect(fetchAbout).toHaveBeenCalledTimes(1);
  });

  it.each<[string, Partial<ServerAbout>]>([
    ["read-only", { read_only: true }],
    ["CityHall", { cityhall_mode: true }],
  ])("reads every 2 s while the Daemon is restarting, and is not restartable when %s", async (_name, mode) => {
    const fetchAbout = vi.spyOn(api, "fetchAbout").mockResolvedValue(aboutWith(reportWith({ restarting: true }), mode));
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

describe("useAboutWatch restart state", () => {
  beforeEach(() => {
    vi.useFakeTimers();
  });

  afterEach(() => {
    setServerDown(false);
    vi.useRealTimers();
    vi.restoreAllMocks();
  });

  it("holds restartRequested past a read started before the accept and a reconnect to the same Daemon", async () => {
    let answerEarly!: (about: ServerAbout) => void;
    const early = new Promise<ServerAbout>((resolve) => (answerEarly = resolve));
    vi.spyOn(api, "fetchAbout")
      .mockReturnValueOnce(early)
      .mockResolvedValue(aboutWith(reportWith({ restarting: true })));
    const { result } = renderHook(() => useAboutWatch());
    act(() => result.current.restartAccepted());
    expect(result.current.restartRequested).toBe(true);
    await advance(0);
    expect(result.current.replaced?.status.restarting).toBe(true);

    answerEarly(aboutWith(null));
    await advance(0);
    expect(result.current.restartRequested).toBe(true);
    expect(result.current.replaced?.status.restarting).toBe(true);

    act(() => setServerDown(true));
    act(() => setServerDown(false));
    await advance(0);
    expect(result.current.restartRequested).toBe(true);
  });

  it("re-reads when only the Daemon epoch changes, and clears restartRequested on the new Daemon's answer", async () => {
    const fetchAbout = vi.spyOn(api, "fetchAbout").mockResolvedValue(aboutWith(reportWith({ restarting: true })));
    const { result } = renderHook(() => useAboutWatch());
    act(() => result.current.restartAccepted());
    await advance(0);
    fetchAbout.mockResolvedValue(aboutWith(null));
    const reads = fetchAbout.mock.calls.length;
    act(() => noteDaemonChanged());
    expect(fetchAbout).toHaveBeenCalledTimes(reads + 1);
    await advance(0);
    expect(result.current.restartRequested).toBe(false);
    expect(result.current.replaced).toBeNull();
  });

  it("resolves refresh with the answer of a read that started during it", async () => {
    let answerFirst!: (about: ServerAbout) => void;
    vi.spyOn(api, "fetchAbout")
      .mockResolvedValueOnce(aboutWith(null))
      .mockReturnValueOnce(new Promise<ServerAbout>((resolve) => (answerFirst = resolve)))
      .mockResolvedValue(aboutWith(reportWith({ report_id: 8 })));
    const { result } = renderHook(() => useAboutWatch());
    await advance(0);
    let refreshed: ServerAbout | null = null;
    act(() => void result.current.refresh().then((about) => (refreshed = about)));
    act(() => noteDaemonChanged());
    answerFirst(aboutWith(null));
    await advance(0);
    expect(refreshed).toEqual(aboutWith(reportWith({ report_id: 8 })));
  });

  it("applies a restart failure when every About read takes longer than the 2 s poll", async () => {
    const slow = (about: ServerAbout) => new Promise<ServerAbout>((resolve) => setTimeout(() => resolve(about), 2_500));
    vi.spyOn(api, "fetchAbout")
      .mockResolvedValueOnce(aboutWith(reportWith()))
      .mockImplementation(() => slow(aboutWith(reportWith({ restart_failure: "exec failed" }))));
    const { result } = renderHook(() => useAboutWatch());
    await advance(0);
    act(() => result.current.restartAccepted());
    await advance(10_000);
    expect(result.current.restartRequested).toBe(false);
    expect(result.current.replaced?.status.restart_failure).toBe("exec failed");
  });

  it("reads every 2 s after the accept, before the Daemon reports restarting", async () => {
    const fetchAbout = vi
      .spyOn(api, "fetchAbout")
      .mockResolvedValueOnce(aboutWith(reportWith()))
      .mockReturnValue(new Promise(() => {}));
    const { result } = renderHook(() => useAboutWatch());
    await advance(0);
    act(() => result.current.restartAccepted());
    expect(fetchAbout).toHaveBeenCalledTimes(2);
    expect(fetchAbout.mock.calls[1][0]).toBeInstanceOf(AbortSignal);
    await advance(2_000);
    expect(fetchAbout).toHaveBeenCalledTimes(3);
  });

  it.each<[string, ServerAbout]>([
    ["no report", aboutWith(null)],
    ["a report no longer restarting", aboutWith(reportWith({ restarting: false }))],
  ])("clears restartRequested on an answer to a read after the accept with %s", async (_name, answer) => {
    vi.spyOn(api, "fetchAbout").mockResolvedValueOnce(aboutWith(reportWith())).mockResolvedValue(answer);
    const { result } = renderHook(() => useAboutWatch());
    await advance(0);
    act(() => result.current.restartAccepted());
    expect(result.current.restartRequested).toBe(true);
    await advance(0);
    expect(result.current.restartRequested).toBe(false);
  });
});
