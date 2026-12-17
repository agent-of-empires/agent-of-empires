// @vitest-environment jsdom

import { renderHook, act } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { PluginUiNotification, PluginUiState } from "../lib/api";
import { fetchPluginUiState } from "../lib/api";
import { reportError, reportInfo, reportOpenLink } from "../lib/toastBus";
import { usePluginUiState } from "./usePluginUiState";

vi.mock("../lib/api", () => ({ fetchPluginUiState: vi.fn() }));
vi.mock("../lib/toastBus", () => ({ reportError: vi.fn(), reportInfo: vi.fn(), reportOpenLink: vi.fn() }));

const fetchMock = vi.mocked(fetchPluginUiState);

const note = (seq: number, title: string, over: Partial<PluginUiNotification> = {}): PluginUiNotification => ({
  seq,
  plugin_id: "acme.kit",
  tone: "info",
  title,
  ...over,
});
const snapshot = (...notifications: PluginUiNotification[]): PluginUiState => ({ entries: [], notifications });
const tick = (ms: number) => act(() => vi.advanceTimersByTimeAsync(ms));

/** Serve `polls` in order (the last one repeats) and mount the hook. */
function mountPolling(...polls: PluginUiState[]) {
  for (const poll of polls.slice(0, -1)) fetchMock.mockResolvedValueOnce(poll);
  fetchMock.mockResolvedValue(polls[polls.length - 1]!);
  return renderHook(() => usePluginUiState());
}

beforeEach(() => {
  vi.useFakeTimers();
  vi.resetAllMocks();
});
afterEach(() => vi.useRealTimers());

describe("usePluginUiState notifications", () => {
  it("adopts the first backlog silently, then toasts only newer seqs once", async () => {
    const failed = note(2, "Build failed", { tone: "danger", body: "tests" });
    mountPolling(snapshot(note(1, "old")), snapshot(note(1, "old"), failed));
    await tick(0);
    expect(reportError).not.toHaveBeenCalled();
    expect(reportInfo).not.toHaveBeenCalled();
    await tick(3000);
    await tick(3000);
    expect(vi.mocked(reportError).mock.calls).toEqual([["Build failed: tests"]]);
  });

  it("re-seeds when the ring resets (daemon restart) so new toasts fire", async () => {
    const restarted = note(1, "after restart");
    mountPolling(snapshot(note(5, "old")), snapshot(restarted), snapshot(restarted, note(2, "fresh")));
    await tick(0);
    await tick(3000);
    expect(reportInfo).not.toHaveBeenCalled();
    await tick(3000);
    expect(vi.mocked(reportInfo).mock.calls).toEqual([["fresh"]]);
  });

  it("routes a notification carrying an href to the click-to-open toast", async () => {
    const link = note(2, "Open link", { href: "https://example.com/pr/1" });
    mountPolling(snapshot(note(1, "seed")), snapshot(note(1, "seed"), link));
    await tick(0);
    await tick(3000);
    expect(reportOpenLink).toHaveBeenCalledWith("Open link", "https://example.com/pr/1");
    expect(reportInfo).not.toHaveBeenCalled();
  });

  it("keeps the tone of a notification carrying a deep link", async () => {
    const path = "/plugins/acme.kit/approvals?link=ab12";
    const danger = note(2, "Approve?", { tone: "danger", link: path });
    const info = note(3, "FYI", { link: path });
    mountPolling(snapshot(note(1, "seed")), snapshot(note(1, "seed"), danger, info));
    await tick(0);
    await tick(3000);
    expect(vi.mocked(reportOpenLink).mock.calls).toEqual([
      ["Approve?", path, "error"],
      ["FYI", path, "info"],
    ]);
    expect(reportError).not.toHaveBeenCalled();
  });
});

describe("usePluginUiState refresh indicator", () => {
  it("does not flip isRefreshing for a poll that settles before the delay", async () => {
    const { result } = mountPolling(snapshot());
    await tick(0);
    await tick(300);
    expect(result.current.isRefreshing).toBe(false);
  });

  it.each([snapshot(), null])("shows only for a slow poll and clears when it settles with %j", async (settled) => {
    let resolve!: (v: PluginUiState | null) => void;
    fetchMock.mockReturnValueOnce(new Promise((r) => (resolve = r)));
    fetchMock.mockResolvedValue(snapshot());
    const { result } = renderHook(() => usePluginUiState());
    await tick(100);
    expect(result.current.isRefreshing).toBe(false);
    await tick(200);
    expect(result.current.isRefreshing).toBe(true);
    await act(async () => resolve(settled));
    expect(result.current.isRefreshing).toBe(false);
  });
});

describe("usePluginUiState hung request", () => {
  it("abandons a request that never settles after 15s and polls again", async () => {
    // Native AbortSignal.timeout ignores fake timers; route it through the faked setTimeout.
    vi.spyOn(AbortSignal, "timeout").mockImplementation((ms) => {
      const controller = new AbortController();
      setTimeout(() => controller.abort(), ms);
      return controller.signal;
    });
    fetchMock.mockImplementationOnce(
      (init) => new Promise((resolve) => init?.signal?.addEventListener("abort", () => resolve(null))),
    );
    fetchMock.mockResolvedValue(snapshot());
    const { result } = renderHook(() => usePluginUiState());
    await tick(300);
    expect(result.current.isRefreshing).toBe(true);
    expect(fetchMock).toHaveBeenCalledTimes(1);
    await tick(15_000);
    await tick(3000);
    expect(fetchMock).toHaveBeenCalledTimes(2);
    expect(result.current.isRefreshing).toBe(false);
  });
});

describe("usePluginUiState registry revision", () => {
  it("publishes the registry revision even when UI entries stay empty", async () => {
    const { result } = mountPolling({ ...snapshot(), registry_revision: 4 }, { ...snapshot(), registry_revision: 5 });
    await tick(0);
    expect(result.current.registryRevision).toBe(4);
    await tick(3000);
    expect(result.current.registryRevision).toBe(5);
  });
});

describe("usePluginUiState pages", () => {
  it("is null before the first snapshot, then keeps one identity while pages are unchanged", async () => {
    const page = {
      plugin_id: "acme.kit",
      id: "board",
      title: "Board",
      icon: null,
      url: "/api/plugins/acme.kit/pages/board",
      capabilities: [],
    };
    const withPages = (): PluginUiState => ({ ...snapshot(), pages: [{ ...page }] });
    const { result } = mountPolling(withPages(), withPages(), { ...snapshot(), pages: [] });
    expect(result.current.pages).toBeNull();
    await tick(0);
    const first = result.current.pages;
    expect(first).toEqual([page]);
    await tick(3000);
    expect(result.current.pages).toBe(first);
    await tick(3000);
    expect(result.current.pages).toEqual([]);
  });
});

describe("usePluginUiState generation", () => {
  const revised = (revisions: Record<string, Record<string, number>>): PluginUiState => ({
    ...snapshot(),
    revisions,
  });

  it("holds while revisions only advance", async () => {
    const { result } = mountPolling(
      revised({ "acme.kit": { s1: 1 } }),
      revised({ "acme.kit": { s1: 2 } }),
      revised({ "acme.kit": { s1: 2 } }),
    );
    await tick(0);
    await tick(3000);
    await tick(3000);
    expect(result.current.generation).toBe(0);
  });

  it("moves after a failed poll recovers", async () => {
    const good = revised({ "acme.kit": { s1: 1 } });
    fetchMock.mockResolvedValueOnce(good).mockResolvedValueOnce(null).mockResolvedValue(good);
    const { result } = renderHook(() => usePluginUiState());
    await tick(0);
    await tick(3000);
    expect(result.current.generation).toBe(0);
    await tick(3000);
    expect(result.current.generation).toBe(1);
  });

  it("moves when a revision goes backwards", async () => {
    const { result } = mountPolling(revised({ "acme.kit": { s1: 3 } }), revised({ "acme.kit": { s1: 1 } }));
    await tick(0);
    await tick(3000);
    expect(result.current.generation).toBe(1);
  });

  it("moves when a scope disappears, so its return at a lower revision is not mistaken for unchanged", async () => {
    const { result } = mountPolling(
      revised({ "acme.kit": { s1: 3 } }),
      revised({}),
      revised({ "acme.kit": { s1: 1 } }),
    );
    await tick(0);
    await tick(3000);
    expect(result.current.generation).toBe(1);
    await tick(3000);
    expect(result.current.generation).toBe(1);
  });
});
