// @vitest-environment jsdom
import { beforeEach, describe, expect, it, vi } from "vitest";
import { act, renderHook, waitFor } from "@testing-library/react";

const surfaces = vi.fn();
vi.mock("../../lib/api", () => ({
  fetchSessionSurfaces: (id: string, signal?: AbortSignal) => surfaces(id, signal),
}));

const { entries, registryRevision, configRevision } = vi.hoisted(() => ({
  entries: { current: [] as { plugin_id: string }[] },
  registryRevision: { current: 0 },
  configRevision: { current: 0 },
}));
vi.mock("../../lib/pluginUiContext", () => ({
  usePluginUiEntries: () => entries.current,
  usePluginUiGeneration: () => 0,
  usePluginUiRegistryRevision: () => registryRevision.current,
  usePluginUiConfigRevision: () => configRevision.current,
}));

import { useDeviceSurface } from "../useSessionSurfaces";
import type { SessionResponse } from "../../lib/types";

const pane = {
  id: "pane-1",
  view: "terminal",
  tool: "claude",
} as SessionResponse;

const paneWithFeed = {
  runtime: "pane",
  terminal: { keys: true, live_send: "single", attachment: "many" },
  structured: {
    transcript: "plugin",
    prompt: "none",
    plan: "none",
    approvals: "none",
    keys: false,
  },
};

describe("useDeviceSurface", () => {
  beforeEach(() => {
    surfaces.mockReset();
    entries.current = [];
    registryRevision.current = 0;
    configRevision.current = 0;
    localStorage.clear();
    localStorage.setItem("aoe-web-surface-preference", "structured");
  });

  it("falls back to the runtime's surface while a failed read retries, then draws cards", async () => {
    surfaces.mockResolvedValueOnce(null).mockResolvedValueOnce(paneWithFeed);
    const { result } = renderHook(() => useDeviceSurface(pane));
    // The preference says cards, but nothing has said this pane serves them, so the terminal
    // is what it actually draws rather than a feed-only panel with nothing behind it.
    await waitFor(() => expect(surfaces).toHaveBeenCalledTimes(1));
    await waitFor(() => expect(result.current.surface).toBe("terminal"));

    await waitFor(() => expect(surfaces).toHaveBeenCalledTimes(2), {
      timeout: 3000,
    });
    await waitFor(() => expect(result.current.surface).toBe("structured"), {
      timeout: 3000,
    });
    expect(result.current.canChoose).toBe(true);
  });

  it("re-reads when the Session's agent changes", async () => {
    surfaces.mockResolvedValue(paneWithFeed);
    const { result, rerender } = renderHook(({ session }) => useDeviceSurface(session), {
      initialProps: { session: pane },
    });
    await waitFor(() => expect(result.current.canChoose).toBe(true));
    const firstReads = surfaces.mock.calls.length;

    rerender({ session: { ...pane, tool: "omp" } as SessionResponse });
    await waitFor(() => expect(surfaces.mock.calls.length).toBeGreaterThan(firstReads));
  });

  it("waits for the document instead of pinning cards on a pane", async () => {
    // Until the read answers, the runtime's own surface is the one shown, and the pane is not
    // remembered as a card pane, so a failed read cannot strand it on a panel with no feed.
    let answer: (document: typeof paneWithFeed | null) => void = () => {};
    surfaces.mockImplementation(() => new Promise((resolve) => (answer = resolve)));
    const { result } = renderHook(() => useDeviceSurface(pane));
    await waitFor(() => expect(surfaces).toHaveBeenCalledTimes(1));
    expect(result.current.surface).toBe("terminal");
    expect(result.current.cardSessions.size).toBe(0);

    answer(paneWithFeed);
    await waitFor(() => expect(result.current.surface).toBe("structured"));
    await waitFor(() => expect([...result.current.cardSessions]).toEqual([pane.id]));
  });

  it("does not re-read when only the Session's polled facts change", async () => {
    // Every timed poll delivers a new row object; only its scalars may trigger a read.
    surfaces.mockResolvedValue(paneWithFeed);
    const { result, rerender } = renderHook(({ session }) => useDeviceSurface(session), {
      initialProps: { session: pane },
    });
    await waitFor(() => expect(result.current.surface).toBe("structured"));

    rerender({
      session: {
        ...pane,
        status: "running",
        title: "renamed",
      } as SessionResponse,
    });
    await waitFor(() => expect(result.current.surface).toBe("structured"));
    expect(surfaces).toHaveBeenCalledTimes(1);
  });

  it("keeps the cards it drew when a re-read fails", async () => {
    // A plugin installed mid-session re-reads the document; a lost answer must not swap the
    // panel back to a terminal this device chose not to draw.
    surfaces.mockResolvedValueOnce(paneWithFeed).mockResolvedValue(null);
    const { result, rerender } = renderHook(() => useDeviceSurface(pane));
    await waitFor(() => expect(result.current.surface).toBe("structured"));

    entries.current = [{ plugin_id: "acme.feed" }];
    rerender();
    await waitFor(() => expect(surfaces.mock.calls.length).toBeGreaterThan(1));
    await waitFor(() => expect(result.current.surface).toBe("structured"));
  });

  it("drops a remembered pane when returning to it and its read fails", async () => {
    // The pane was drawn as cards, another Session is open, and the read on return fails:
    // the failed read resolves it to its terminal, so its id must leave the prediction set
    // instead of suppressing the keyboard on the next mobile selection.
    const other = {
      id: "pane-2",
      view: "terminal",
      tool: "claude",
    } as SessionResponse;
    surfaces.mockResolvedValueOnce(paneWithFeed);
    const { result, rerender } = renderHook(({ session }) => useDeviceSurface(session), {
      initialProps: { session: pane },
    });
    await waitFor(() => expect([...result.current.cardSessions]).toEqual([pane.id]));

    surfaces.mockResolvedValueOnce(paneWithFeed);
    rerender({ session: other });
    await waitFor(() => expect([...result.current.cardSessions]).toEqual([pane.id, other.id]));

    surfaces.mockResolvedValue(null);
    rerender({ session: pane });
    await waitFor(() => expect(result.current.surface).toBe("terminal"));
    await waitFor(() => expect(result.current.cardSessions.has(pane.id)).toBe(false));
  });

  it("drops the cards it drew once this device defaults the pane to its terminal", async () => {
    // A pane drawn as cards must not stay a card Session after the device picks the terminal,
    // or the stack keeps a feed that is no longer on screen and a phone tap skips the keyboard.
    surfaces.mockResolvedValue(paneWithFeed);
    const { result, rerender } = renderHook(() => useDeviceSurface(pane));
    await waitFor(() => expect(result.current.surface).toBe("structured"));
    await waitFor(() => expect([...result.current.cardSessions]).toEqual([pane.id]));

    act(() => result.current.choose("terminal"));
    await waitFor(() => expect(result.current.surface).toBe("terminal"));
    await waitFor(() => expect([...result.current.cardSessions]).toEqual([]));

    // A re-read in flight keeps the terminal, not the cards the id used to stand for.
    surfaces.mockImplementation(() => new Promise(() => {}));
    entries.current = [{ plugin_id: "acme.feed" }];
    rerender();
    await waitFor(() => expect(surfaces.mock.calls.length).toBeGreaterThan(1));
    expect(result.current.surface).toBe("terminal");
  });

  it("does not keep a drawn surface across a runtime change", async () => {
    // A Session that becomes a pane has not been drawn in its new runtime, so what it drew as a
    // worker does not stand in for a document that has not answered yet.
    const workerDoc = { ...paneWithFeed, runtime: "worker", terminal: null };
    surfaces.mockResolvedValueOnce(workerDoc);
    const worker = {
      id: "pane-1",
      view: "structured",
      tool: "claude",
    } as SessionResponse;
    const { result, rerender } = renderHook(({ session }) => useDeviceSurface(session), {
      initialProps: { session: worker },
    });
    await waitFor(() => expect(result.current.surface).toBe("structured"));

    surfaces.mockImplementation(() => new Promise(() => {}));
    rerender({ session: { ...worker, view: "terminal" } });
    await waitFor(() => expect(surfaces).toHaveBeenCalledTimes(2));
    expect(result.current.surface).toBe("terminal");
  });

  it("asks again when the connection returns", async () => {
    // Three failed attempts leave the panel on the runtime's surface; the connection coming
    // back is what can make the document readable again.
    surfaces.mockResolvedValue(null);
    const { result } = renderHook(() => useDeviceSurface(pane));
    await waitFor(() => expect(surfaces.mock.calls.length).toBeGreaterThanOrEqual(3), { timeout: 5000 });
    expect(result.current.canChoose).toBe(false);
    const reads = surfaces.mock.calls.length;

    surfaces.mockResolvedValue(paneWithFeed);
    act(() => {
      window.dispatchEvent(new Event("online"));
    });
    await waitFor(() => expect(surfaces.mock.calls.length).toBeGreaterThan(reads));
    await waitFor(() => expect(result.current.surface).toBe("structured"));
  });

  it("follows another tab's choice", async () => {
    surfaces.mockResolvedValue(paneWithFeed);
    const { result } = renderHook(() => useDeviceSurface(pane));
    await waitFor(() => expect(result.current.surface).toBe("structured"));

    act(() => {
      localStorage.setItem("aoe-web-surface-preference", "terminal");
      window.dispatchEvent(new StorageEvent("storage", { key: "aoe-web-surface-preference" }));
    });
    await waitFor(() => expect(result.current.surface).toBe("terminal"));
  });

  it("does not reuse cards for a pane another tab moved to the terminal", async () => {
    const other = {
      id: "pane-2",
      view: "terminal",
      tool: "claude",
    } as SessionResponse;
    surfaces.mockResolvedValueOnce(paneWithFeed);
    const { result, rerender } = renderHook(({ session }) => useDeviceSurface(session), {
      initialProps: { session: pane },
    });
    await waitFor(() => expect([...result.current.cardSessions]).toEqual([pane.id]));

    surfaces.mockResolvedValueOnce(null);
    rerender({ session: other });
    await waitFor(() => expect(result.current.surface).toBe("terminal"));

    act(() => {
      localStorage.setItem("aoe-web-surface-preference", "terminal");
      window.dispatchEvent(new StorageEvent("storage", { key: "aoe-web-surface-preference" }));
    });
    await waitFor(() => expect([...result.current.cardSessions]).toEqual([]));

    surfaces.mockImplementation(() => new Promise(() => {}));
    rerender({ session: pane });
    await waitFor(() => expect(surfaces.mock.calls.length).toBeGreaterThan(2));
    expect(result.current.surface).toBe("terminal");
    expect([...result.current.cardSessions]).toEqual([]);
  });

  it("keeps no card id for a pane once this device defaults its panes to the terminal", async () => {
    // A on cards, open C, choose the terminal on C, tap A with A's read still in flight: A
    // must draw the terminal this device now asks for, and its id must not survive as a
    // prediction that suppresses the keyboard that terminal needs.
    const other = {
      id: "pane-2",
      view: "terminal",
      tool: "claude",
    } as SessionResponse;
    surfaces.mockResolvedValue(paneWithFeed);
    const { result, rerender } = renderHook(({ session }) => useDeviceSurface(session), {
      initialProps: { session: pane },
    });
    await waitFor(() => expect([...result.current.cardSessions]).toEqual([pane.id]));

    rerender({ session: other });
    await waitFor(() => expect(result.current.surface).toBe("structured"));
    act(() => result.current.choose("terminal"));
    await waitFor(() => expect(result.current.surface).toBe("terminal"));
    await waitFor(() => expect([...result.current.cardSessions]).toEqual([]));

    surfaces.mockImplementation(() => new Promise(() => {}));
    rerender({ session: pane });
    await waitFor(() => expect(surfaces.mock.calls.length).toBeGreaterThan(2));
    expect(result.current.surface).toBe("terminal");
    expect([...result.current.cardSessions]).toEqual([]);
  });

  it("discards a surface document whose runtime disagrees with the row", async () => {
    localStorage.setItem("aoe-web-surface-preference", "auto");
    const workerDoc = { ...paneWithFeed, runtime: "worker", terminal: null };
    surfaces.mockResolvedValueOnce(workerDoc).mockResolvedValue(null);
    const { result, rerender } = renderHook(({ session }) => useDeviceSurface(session), {
      initialProps: { session: pane },
    });
    await waitFor(() => expect(surfaces.mock.calls.length).toBeGreaterThan(1), { timeout: 3000 });
    // The row is still the terminal pane, so the worker answer is discarded and the selected
    // Session stays on the terminal it can render instead of a structured stack that excludes it.
    expect(result.current.surface).toBe("terminal");

    surfaces.mockResolvedValue(workerDoc);
    rerender({ session: { ...pane, view: "structured" } });
    await waitFor(() => expect(result.current.surface).toBe("structured"));
  });

  it("re-reads when the plugin registry changes without new UI entries", async () => {
    const withoutFeed = {
      ...paneWithFeed,
      structured: { ...paneWithFeed.structured, transcript: "none" },
    };
    surfaces.mockResolvedValueOnce(paneWithFeed).mockResolvedValueOnce(withoutFeed).mockResolvedValueOnce(paneWithFeed);
    const { result, rerender } = renderHook(() => useDeviceSurface(pane));
    await waitFor(() => expect(result.current.canChoose).toBe(true));

    // Enable or disable a provider from another client; the UI entries stay empty.
    act(() => {
      registryRevision.current = 1;
    });
    rerender();
    await waitFor(() => expect(surfaces).toHaveBeenCalledTimes(2));
    await waitFor(() => expect(result.current.canChoose).toBe(false));
    expect(result.current.surface).toBe("terminal");

    act(() => {
      registryRevision.current = 2;
    });
    rerender();
    await waitFor(() => expect(surfaces).toHaveBeenCalledTimes(3));
    await waitFor(() => expect(result.current.canChoose).toBe(true));
    expect(result.current.surface).toBe("structured");
  });

  it("re-reads an open pane when the effective configuration changes", async () => {
    // Another client adds a custom_agents entry for the pane's tool: the Daemon recomputes
    // transcript ownership, and the open pane must leave cards for its terminal without a reload.
    const withoutFeed = {
      ...paneWithFeed,
      structured: { ...paneWithFeed.structured, transcript: "none" },
    };
    surfaces.mockResolvedValueOnce(paneWithFeed).mockResolvedValueOnce(withoutFeed);
    const { result, rerender } = renderHook(() => useDeviceSurface(pane));
    await waitFor(() => expect(result.current.canChoose).toBe(true));

    act(() => {
      configRevision.current = 1;
    });
    rerender();
    await waitFor(() => expect(surfaces).toHaveBeenCalledTimes(2));
    await waitFor(() => expect(result.current.surface).toBe("terminal"));
    await waitFor(() => expect(result.current.canChoose).toBe(false));
    expect([...result.current.cardSessions]).toEqual([]);
  });

  it("does not predict cards for an inactive pane after a capability change", async () => {
    // Mobile auto-open: A shown as cards, switch to B, then disable A's provider from another
    // client. B's re-read confirms B at the new revision, but A's remembered cards were
    // confirmed before it, so tapping A must still raise the keyboard its terminal needs.
    const other = { id: "pane-2", view: "terminal", tool: "claude" } as SessionResponse;
    const withoutFeed = {
      ...paneWithFeed,
      structured: { ...paneWithFeed.structured, transcript: "none" },
    };
    surfaces.mockResolvedValue(paneWithFeed);
    const { result, rerender } = renderHook(({ session }) => useDeviceSurface(session), {
      initialProps: { session: pane },
    });
    await waitFor(() => expect([...result.current.predictedCards]).toEqual([pane.id]));

    rerender({ session: other });
    await waitFor(() => expect([...result.current.predictedCards]).toEqual([pane.id, other.id]));

    act(() => {
      registryRevision.current = 1;
    });
    rerender({ session: other });
    await waitFor(() => expect(surfaces).toHaveBeenCalledTimes(3));
    await waitFor(() => expect(result.current.predictedCards.has(other.id)).toBe(true));
    expect(result.current.predictedCards.has(pane.id)).toBe(false);
    // The stack still keeps A's feed mounted until A's own read answers.
    expect(result.current.cardSessions.has(pane.id)).toBe(true);

    surfaces.mockResolvedValueOnce(withoutFeed);
    rerender({ session: pane });
    await waitFor(() => expect(result.current.surface).toBe("terminal"));
    await waitFor(() => expect(result.current.cardSessions.has(pane.id)).toBe(false));
  });

  it("remembers a pane it drew as cards for the stack's keep-alive", async () => {
    surfaces.mockResolvedValue(paneWithFeed);
    const { result } = renderHook(() => useDeviceSurface(pane));
    await waitFor(() => expect(result.current.surface).toBe("structured"));
    act(() => {});
    expect([...result.current.cardSessions]).toEqual([pane.id]);
  });

  it("does not re-expose remembered pane cards through a worker under auto", async () => {
    // A on cards, open C, choose the terminal on C, open worker W, then tap A with A's read
    // pending. The auto preference W resolves to structured must not revive A's remembered id
    // and suppress the keyboard on the terminal A draws.
    const other = {
      id: "pane-2",
      view: "terminal",
      tool: "claude",
    } as SessionResponse;
    const worker = {
      id: "worker-1",
      view: "structured",
      tool: "claude",
    } as SessionResponse;
    const workerDoc = { ...paneWithFeed, runtime: "worker", terminal: null };
    surfaces.mockResolvedValue(paneWithFeed);
    const { result, rerender } = renderHook(({ session }) => useDeviceSurface(session), {
      initialProps: { session: pane },
    });
    await waitFor(() => expect([...result.current.cardSessions]).toEqual([pane.id]));

    rerender({ session: other });
    await waitFor(() => expect(result.current.surface).toBe("structured"));
    act(() => result.current.choose("terminal"));
    await waitFor(() => expect(result.current.surface).toBe("terminal"));

    surfaces.mockResolvedValue(workerDoc);
    rerender({ session: worker });
    await waitFor(() => expect(result.current.surface).toBe("structured"));
    expect([...result.current.cardSessions]).toEqual([]);

    surfaces.mockImplementation(() => new Promise(() => {}));
    rerender({ session: pane });
    await waitFor(() => expect(result.current.surface).toBe("terminal"));
    expect([...result.current.cardSessions]).toEqual([]);
  });
});
