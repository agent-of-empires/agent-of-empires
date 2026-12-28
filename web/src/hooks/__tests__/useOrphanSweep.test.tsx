// @vitest-environment jsdom

import { act, renderHook } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";

vi.mock("../../lib/api", () => ({ fetchAllSessions: vi.fn() }));
vi.mock("../../lib/acpDrafts", () => ({ sweepOrphanDrafts: vi.fn(), storedDraftSessionIds: vi.fn(() => []) }));
vi.mock("../../components/diff/comments/storage", () => ({
  sweepOrphanComments: vi.fn(),
  storedCommentSessionIds: vi.fn(() => []),
}));
vi.mock("../../lib/paneLayout", () => ({ sweepOrphanPaneLayouts: vi.fn(), storedLayoutSessionIds: vi.fn(() => []) }));
vi.mock("../../lib/diffScope", () => ({ sweepOrphanDiffScopes: vi.fn(), storedDiffScopeSessionIds: vi.fn(() => []) }));
vi.mock("../../lib/terminalComposeDrafts", () => ({
  sweepOrphanComposeDrafts: vi.fn(),
  storedComposeDraftSessionIds: vi.fn(() => []),
}));
vi.mock("../acpSession/stateCache", () => ({ sweepOrphanAcpState: vi.fn(), storedAcpSessionIds: vi.fn(() => []) }));

import { fetchAllSessions, type SessionsEnvelope } from "../../lib/api";
import { storedDraftSessionIds, sweepOrphanDrafts } from "../../lib/acpDrafts";
import { sweepOrphanComments } from "../../components/diff/comments/storage";
import { sweepOrphanPaneLayouts } from "../../lib/paneLayout";
import { sweepOrphanDiffScopes } from "../../lib/diffScope";
import { sweepOrphanComposeDrafts } from "../../lib/terminalComposeDrafts";
import { sweepOrphanAcpState } from "../acpSession/stateCache";
import type { SessionResponse } from "../../lib/types";
import { recordStoredSessions, useOrphanSweep } from "../useOrphanSweep";

const rows = (...ids: string[]) => ids.map((id) => ({ id }) as SessionResponse);
const snapshot = (...ids: string[]): SessionsEnvelope => ({
  sessions: rows(...ids),
  workspace_ordering: [],
  cursor: { epoch: "boot", revision: 1n },
});
// "home", the home terminal's owner, is always kept: it is no Session.
const swept = () => [...vi.mocked(sweepOrphanDrafts).mock.calls[0]![0]].sort();

beforeEach(() => vi.clearAllMocks());

describe("useOrphanSweep", () => {
  it("sweeps with the live ids alone when the trash is empty", () => {
    renderHook(() => useOrphanSweep(rows("a", "b"), true, false, false, 0));
    expect(swept()).toEqual(["a", "b", "home"]);
    for (const sweep of [
      sweepOrphanComments,
      sweepOrphanPaneLayouts,
      sweepOrphanDiffScopes,
      sweepOrphanComposeDrafts,
      sweepOrphanAcpState,
    ]) {
      expect(sweep).toHaveBeenCalledWith(new Set(["a", "b", "home"]));
    }
    expect(fetchAllSessions).not.toHaveBeenCalled();
  });

  it("waits for the first list", () => {
    renderHook(() => useOrphanSweep([], false, false, false, 0));
    expect(sweepOrphanDrafts).not.toHaveBeenCalled();
  });

  // A failed read settles as loaded with no sessions, and an incomplete one omits some: neither may wipe state.
  it.each([
    { read: "failed", error: true, incomplete: false, sessions: [] as SessionResponse[] },
    { read: "incomplete", error: false, incomplete: true, sessions: rows("a") },
  ])("does not sweep while the first read is $read, then sweeps once with the first good list", (first) => {
    const { rerender } = renderHook(
      ({ error, incomplete, sessions }) => useOrphanSweep(sessions, true, error, incomplete, 0),
      { initialProps: first },
    );
    for (const sweep of [
      sweepOrphanDrafts,
      sweepOrphanComments,
      sweepOrphanPaneLayouts,
      sweepOrphanDiffScopes,
      sweepOrphanComposeDrafts,
      sweepOrphanAcpState,
    ]) {
      expect(sweep).not.toHaveBeenCalled();
    }

    rerender({ ...first, error: false, incomplete: false, sessions: rows("a", "b") });
    expect(sweepOrphanDrafts).toHaveBeenCalledTimes(1);
    expect(swept()).toEqual(["a", "b", "home"]);
    for (const sweep of [
      sweepOrphanComments,
      sweepOrphanPaneLayouts,
      sweepOrphanDiffScopes,
      sweepOrphanComposeDrafts,
      sweepOrphanAcpState,
    ]) {
      expect(sweep).toHaveBeenCalledTimes(1);
    }
  });

  it("takes the whole inventory from one snapshot, plus sessions created while it was in flight", async () => {
    let resolve: (value: SessionsEnvelope | null) => void = () => {};
    vi.mocked(fetchAllSessions).mockReturnValue(new Promise((r) => (resolve = r)));
    const { rerender } = renderHook(({ sessions }) => useOrphanSweep(sessions, true, false, false, 1), {
      initialProps: { sessions: rows("a") },
    });
    expect(sweepOrphanDrafts).not.toHaveBeenCalled();

    rerender({ sessions: rows("a", "created-meanwhile") });
    // `restored` left the trash after the list was read; only the all-scope snapshot still has it.
    await act(async () => resolve(snapshot("a", "restored", "t")));

    expect(swept()).toEqual(["a", "created-meanwhile", "home", "restored", "t"]);
    expect(vi.mocked(sweepOrphanComments).mock.calls[0]![0]).toEqual(
      new Set(["a", "created-meanwhile", "home", "restored", "t"]),
    );
    expect(sweepOrphanPaneLayouts).toHaveBeenCalledWith(new Set(["a", "created-meanwhile", "home", "restored", "t"]));
    expect(sweepOrphanDiffScopes).toHaveBeenCalledWith(new Set(["a", "created-meanwhile", "home", "restored", "t"]));
    expect(sweepOrphanComposeDrafts).toHaveBeenCalledWith(new Set(["a", "created-meanwhile", "home", "restored", "t"]));
    expect(sweepOrphanAcpState).toHaveBeenCalledWith(new Set(["a", "created-meanwhile", "home", "restored", "t"]));
    expect(fetchAllSessions).toHaveBeenCalledTimes(1);
  });

  it.each([
    ["fails", { error: true, incomplete: false }],
    ["is incomplete", { error: false, incomplete: true }],
  ])("skips the sweep when the newest list %s by the time the inventory arrives", async (_, newest) => {
    const inventory = Promise.withResolvers<SessionsEnvelope | null>();
    vi.mocked(fetchAllSessions).mockReturnValue(inventory.promise);
    const { rerender } = renderHook(({ error, incomplete }) => useOrphanSweep(rows("a"), true, error, incomplete, 1), {
      initialProps: { error: false, incomplete: false },
    });
    expect(fetchAllSessions).toHaveBeenCalledTimes(1);
    // A session created after the inventory was read is in neither list.
    rerender(newest);
    await act(async () => inventory.resolve(snapshot("a", "t")));
    for (const sweep of [
      sweepOrphanDrafts,
      sweepOrphanComments,
      sweepOrphanPaneLayouts,
      sweepOrphanDiffScopes,
      sweepOrphanComposeDrafts,
      sweepOrphanAcpState,
    ]) {
      expect(sweep).not.toHaveBeenCalled();
    }
  });

  it.each([
    ["cannot be read", null],
    ["is incomplete", { ...snapshot("a"), incomplete: true }],
  ])("skips the sweep when the inventory %s, and sweeps only once", async (_, inventory) => {
    vi.mocked(fetchAllSessions).mockResolvedValue(inventory);
    const { rerender } = renderHook(({ sessions }) => useOrphanSweep(sessions, true, false, false, 1), {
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
      sweepOrphanAcpState,
    ]) {
      expect(sweep).not.toHaveBeenCalled();
    }
    expect(fetchAllSessions).toHaveBeenCalledTimes(1);
  });

  // Last: the record is module state.
  it("removes only Sessions stored before the record, and nothing stored if there was none", () => {
    vi.mocked(storedDraftSessionIds).mockReturnValue(["gone", "new"]);
    renderHook(() => useOrphanSweep(rows("a"), true, false, false, 0));
    expect(swept()).toEqual(["a", "gone", "home", "new"]);

    vi.mocked(sweepOrphanDrafts).mockClear();
    vi.mocked(storedDraftSessionIds).mockReturnValueOnce(["gone"]);
    recordStoredSessions();
    // "new" was first stored by another tab after the record, so it may be newer than the list.
    renderHook(() => useOrphanSweep(rows("a"), true, false, false, 0));
    expect(swept()).toEqual(["a", "home", "new"]);
    vi.mocked(storedDraftSessionIds).mockReturnValue([]);
  });
});
