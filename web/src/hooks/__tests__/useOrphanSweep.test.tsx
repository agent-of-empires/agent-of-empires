// @vitest-environment jsdom

import { act, renderHook } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";

vi.mock("../../lib/api", () => ({ fetchAllSessions: vi.fn() }));
vi.mock("../../lib/acpDrafts", () => ({ sweepOrphanDrafts: vi.fn() }));
vi.mock("../../components/diff/comments/storage", () => ({ sweepOrphanComments: vi.fn() }));
vi.mock("../../lib/paneLayout", () => ({ sweepOrphanPaneLayouts: vi.fn() }));
vi.mock("../../lib/diffScope", () => ({ sweepOrphanDiffScopes: vi.fn() }));
vi.mock("../../lib/terminalComposeDrafts", () => ({ sweepOrphanComposeDrafts: vi.fn() }));
vi.mock("../acpSession/stateCache", () => ({ sweepOrphanLabelledRows: vi.fn() }));

import { fetchAllSessions, type SessionsEnvelope } from "../../lib/api";
import { sweepOrphanDrafts } from "../../lib/acpDrafts";
import { sweepOrphanComments } from "../../components/diff/comments/storage";
import { sweepOrphanPaneLayouts } from "../../lib/paneLayout";
import { sweepOrphanDiffScopes } from "../../lib/diffScope";
import { sweepOrphanComposeDrafts } from "../../lib/terminalComposeDrafts";
import { sweepOrphanLabelledRows } from "../acpSession/stateCache";
import type { SessionResponse } from "../../lib/types";
import { useOrphanSweep } from "../useOrphanSweep";

const rows = (...ids: string[]) => ids.map((id) => ({ id }) as SessionResponse);
const snapshot = (...ids: string[]): SessionsEnvelope => ({
  sessions: rows(...ids),
  workspace_ordering: [],
  cursor: { epoch: "boot", revision: 1n },
});
const swept = () => [...vi.mocked(sweepOrphanDrafts).mock.calls[0]![0]].sort();

beforeEach(() => vi.clearAllMocks());

describe("useOrphanSweep", () => {
  it("sweeps with the live ids alone when the trash is empty", () => {
    renderHook(() => useOrphanSweep(rows("a", "b"), true, false, 0));
    expect(swept()).toEqual(["a", "b"]);
    for (const sweep of [
      sweepOrphanComments,
      sweepOrphanPaneLayouts,
      sweepOrphanDiffScopes,
      sweepOrphanComposeDrafts,
      sweepOrphanLabelledRows,
    ]) {
      expect(sweep).toHaveBeenCalledWith(new Set(["a", "b"]));
    }
    expect(fetchAllSessions).not.toHaveBeenCalled();
  });

  it("waits for the first list", () => {
    renderHook(() => useOrphanSweep([], false, false, 0));
    expect(sweepOrphanDrafts).not.toHaveBeenCalled();
  });

  it("does not sweep after a failed first read, then sweeps once with the first good list", () => {
    // A failed read settles as loaded with no sessions and must not wipe state.
    const { rerender } = renderHook(({ error, sessions }) => useOrphanSweep(sessions, true, error, 0), {
      initialProps: { error: true, sessions: [] as SessionResponse[] },
    });
    for (const sweep of [
      sweepOrphanDrafts,
      sweepOrphanComments,
      sweepOrphanPaneLayouts,
      sweepOrphanDiffScopes,
      sweepOrphanComposeDrafts,
      sweepOrphanLabelledRows,
    ]) {
      expect(sweep).not.toHaveBeenCalled();
    }

    rerender({ error: false, sessions: rows("a", "b") });
    expect(sweepOrphanDrafts).toHaveBeenCalledTimes(1);
    expect(swept()).toEqual(["a", "b"]);
    for (const sweep of [
      sweepOrphanComments,
      sweepOrphanPaneLayouts,
      sweepOrphanDiffScopes,
      sweepOrphanComposeDrafts,
      sweepOrphanLabelledRows,
    ]) {
      expect(sweep).toHaveBeenCalledTimes(1);
    }
  });

  it("takes the whole inventory from one snapshot, plus sessions created while it was in flight", async () => {
    let resolve: (value: SessionsEnvelope | null) => void = () => {};
    vi.mocked(fetchAllSessions).mockReturnValue(new Promise((r) => (resolve = r)));
    const { rerender } = renderHook(({ sessions }) => useOrphanSweep(sessions, true, false, 1), {
      initialProps: { sessions: rows("a") },
    });
    expect(sweepOrphanDrafts).not.toHaveBeenCalled();

    rerender({ sessions: rows("a", "created-meanwhile") });
    // `restored` left the trash after the list was read; only the all-scope snapshot still has it.
    await act(async () => resolve(snapshot("a", "restored", "t")));

    expect(swept()).toEqual(["a", "created-meanwhile", "restored", "t"]);
    expect(vi.mocked(sweepOrphanComments).mock.calls[0]![0]).toEqual(
      new Set(["a", "created-meanwhile", "restored", "t"]),
    );
    expect(sweepOrphanPaneLayouts).toHaveBeenCalledWith(new Set(["a", "created-meanwhile", "restored", "t"]));
    expect(sweepOrphanDiffScopes).toHaveBeenCalledWith(new Set(["a", "created-meanwhile", "restored", "t"]));
    expect(sweepOrphanComposeDrafts).toHaveBeenCalledWith(new Set(["a", "created-meanwhile", "restored", "t"]));
    expect(sweepOrphanLabelledRows).toHaveBeenCalledWith(new Set(["a", "created-meanwhile", "restored", "t"]));
    expect(fetchAllSessions).toHaveBeenCalledTimes(1);
  });

  it("skips the sweep when the inventory cannot be read, and sweeps only once", async () => {
    vi.mocked(fetchAllSessions).mockResolvedValue(null);
    const { rerender } = renderHook(({ sessions }) => useOrphanSweep(sessions, true, false, 1), {
      initialProps: { sessions: rows("a") },
    });
    await act(async () => {});
    rerender({ sessions: rows("a", "b") });
    await act(async () => {});
    for (const sweep of [
      sweepOrphanDrafts,
      sweepOrphanComments,
      sweepOrphanPaneLayouts,
      sweepOrphanDiffScopes,
      sweepOrphanComposeDrafts,
      sweepOrphanLabelledRows,
    ]) {
      expect(sweep).not.toHaveBeenCalled();
    }
    expect(fetchAllSessions).toHaveBeenCalledTimes(1);
  });
});
