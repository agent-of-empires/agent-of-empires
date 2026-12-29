// @vitest-environment jsdom

import { renderHook, act } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { PluginUiEntry, PluginUiNotification, PluginUiState } from "../lib/api";
import { fetchPluginPane, fetchPluginUiState } from "../lib/api";
import { noteDaemonChanged, setServerDown } from "../lib/connectionState";
import { PluginUiProvider } from "../lib/pluginUiContext";
import { reportError, reportInfo, reportOpenLink } from "../lib/toastBus";
import { useLazyPane } from "./useLazyPane";
import { usePluginUiState } from "./usePluginUiState";

vi.mock("../lib/api", () => ({ fetchPluginPane: vi.fn(), fetchPluginUiState: vi.fn() }));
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

describe("usePluginUiState and the phone app", () => {
  it("passes the server's number on once it is known, and again only when it changes", async () => {
    vi.spyOn(navigator, "userAgent", "get").mockReturnValue("Mozilla/5.0 AoEApp/5.2");
    const setCount = vi.fn();
    window.aoeApp = { serverName: "Mac", openServers: vi.fn(), hasSwitcher: vi.fn(), setCount };
    const waiting = (count: number, at: number) => ({ ...snapshot(), needs_you: { count, at } });
    mountPolling(snapshot(), waiting(3, 100), waiting(3, 100), waiting(0, 200));
    await tick(0);
    expect(setCount).not.toHaveBeenCalled();
    for (let i = 0; i < 4; i++) await tick(3000);
    expect(setCount.mock.calls).toEqual([
      [3, 100],
      [0, 200],
    ]);
    delete window.aoeApp;
    vi.restoreAllMocks();
  });
});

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

describe("usePluginUiState capability revisions", () => {
  it("publishes the registry and config revisions even when UI entries stay empty", async () => {
    const { result } = mountPolling(
      { ...snapshot(), registry_revision: 4, config_revision: 7 },
      { ...snapshot(), registry_revision: 5, config_revision: 8 },
    );
    await tick(0);
    expect(result.current.registryRevision).toBe(4);
    expect(result.current.configRevision).toBe(7);
    await tick(3000);
    expect(result.current.registryRevision).toBe(5);
    expect(result.current.configRevision).toBe(8);
  });
});

describe("usePluginUiState identity", () => {
  it("keeps each unchanged value across polls and replaces a changed one", async () => {
    const badge = { plugin_id: "acme.kit", slot: "row-badge", id: "b", session_id: "s1", payload: { text: "1" } };
    const page = { plugin_id: "acme.kit", id: "p", title: "Kit", icon: null, url: "/p", capabilities: [] };
    const poll = (rev: number): PluginUiState => ({
      ...snapshot(),
      entries: [badge],
      revisions: { "acme.kit": { s1: rev } },
      pages: [page],
    });
    const { result } = mountPolling(poll(1), poll(1), poll(2));
    await tick(0);
    const first = result.current;

    await tick(3000);
    expect(result.current.entries).toBe(first.entries);
    expect(result.current.revisions).toBe(first.revisions);
    expect(result.current.pages).toBe(first.pages);

    await tick(3000);
    expect(result.current.revisions).toEqual({ "acme.kit": { s1: 2 } });
    expect(result.current.entries).toBe(first.entries);
  });
});

describe("usePluginUiState generation", () => {
  const revised = (revisions: Record<string, Record<string, number>>): PluginUiState => ({
    ...snapshot(),
    revisions,
  });

  it("moves when a revision goes backwards", async () => {
    const { result } = mountPolling(revised({ "acme.kit": { s1: 3 } }), revised({ "acme.kit": { s1: 1 } }));
    await tick(0);
    await tick(3000);
    expect(result.current.generation).toBe(1);
  });

  it.each([
    { name: "the page's older answer comes last", first: "poll", poll: 2, page: 1, shown: 2 },
    { name: "the poll's newer answer comes last", first: "page", poll: 2, page: 1, shown: 1 },
    { name: "the poll fails last", first: "page", poll: null, page: 2, shown: 2 },
  ])("shows one of two reads that cross, then asks again: $name", async ({ first, poll, page, shown }) => {
    const at = (config_revision: number) => ({ ...revised({ "acme.kit": { s1: 1 } }), config_revision });
    const { result } = mountPolling(at(1));
    await tick(0);
    const answers: Record<string, (state: PluginUiState | null) => void> = {};
    fetchMock
      .mockReturnValueOnce(new Promise((r) => (answers.poll = r)))
      .mockReturnValueOnce(new Promise((r) => (answers.page = r)))
      .mockResolvedValue(at(2));
    await tick(3000);
    void result.current.read();
    const answer = (who: string) => {
      const config = who === "poll" ? poll : page;
      return act(async () => answers[who]!(config === null ? null : at(config)));
    };
    await answer(first);
    await answer(first === "poll" ? "page" : "poll");
    expect(result.current.configRevision).toBe(shown);
    await tick(poll === null ? 3000 : 0);
    expect(result.current.configRevision).toBe(2);
    expect(result.current.generation).toBe(0);
  });

  it.each([
    { name: "keeps an open pane when the same Daemon comes back", restarted: false, pollFails: false, extraLoads: 0 },
    {
      name: "loads an open pane again after a restart no poll noticed",
      restarted: true,
      pollFails: false,
      extraLoads: 1,
    },
    {
      name: "loads an open pane only once more when a poll failed too",
      restarted: true,
      pollFails: true,
      extraLoads: 1,
    },
  ])("$name", async ({ restarted, pollFails, extraLoads }) => {
    fetchMock.mockResolvedValue(revised({ "acme.kit": { s1: 1 } }));
    const paneMock = vi.mocked(fetchPluginPane).mockResolvedValue({ title: "Pane" });
    const entry = { plugin_id: "acme.kit", id: "p", session_id: "s1", slot: "pane", payload: {}, lazy: true };
    const seen: (string | undefined)[] = [];
    renderHook(() => seen.push(useLazyPane(entry as PluginUiEntry)?.status), { wrapper: PluginUiProvider });
    await tick(0);
    expect(seen.at(-1)).toBe("ready");
    seen.length = 0;
    paneMock.mockClear();
    if (pollFails) fetchMock.mockResolvedValueOnce(null);
    act(() => setServerDown(true));
    if (pollFails) await tick(3000);
    act(() => {
      setServerDown(false);
      if (restarted) noteDaemonChanged();
    });
    for (let i = 0; i < 3; i++) await tick(3000);
    expect(paneMock).toHaveBeenCalledTimes(extraLoads);
    expect(seen.filter((status, i) => status === "loading" && seen[i - 1] !== "loading")).toHaveLength(extraLoads);
    expect(seen.at(-1) ?? "ready").toBe("ready");
  });
});
