import { describe, expect, it } from "vitest";

import { bucketSelectionForBulk } from "../sidebarBulk";
import { EMPTY_OPTIMISTIC, optimisticForRow, optimisticKey, withOverride } from "../sidebarOptimistic";
import type { SessionResponse, Workspace } from "../types";

function ws(id: string, over: Partial<SessionResponse>): Workspace {
  return {
    id,
    branch: null,
    projectPath: "/p",
    displayName: id,
    agents: ["claude"],
    primaryAgent: "claude",
    status: "idle",
    sessions: [over] as SessionResponse[],
  };
}

const noOverride = () => EMPTY_OPTIMISTIC;

describe("bucketSelectionForBulk", () => {
  it("splits a mixed selection into per-action eligible subsets", () => {
    const workspaces = [
      ws("live", {}),
      ws("pinned", { pinned_at: "t" }),
      ws("archived", { archived_at: "t" }),
      ws("snoozed", { snoozed_until: "2099-01-01T00:00:00Z" }),
    ];
    const b = bucketSelectionForBulk(workspaces, noOverride);
    expect(b.pinnable.map((w) => w.id)).toEqual(["live"]);
    expect(b.archivable.map((w) => w.id)).toEqual(["live", "pinned"]);
    expect(b.snoozable.map((w) => w.id)).toEqual(["live", "pinned"]);
    expect(b.unpinnable.map((w) => w.id)).toEqual(["pinned"]);
    expect(b.unarchivable.map((w) => w.id)).toEqual(["archived"]);
    expect(b.unsnoozable.map((w) => w.id)).toEqual(["snoozed"]);
  });

  it("buckets each slice of one workspace by its own pending action", () => {
    const archivedSlice = ws("shared", { id: "a", archived_at: null });
    const liveSlice = ws("shared", { id: "b", unread: false });
    const overlay = new Map([
      [optimisticKey("shared", "a"), withOverride(EMPTY_OPTIMISTIC, { archived: true, sessionId: "a" })],
      [optimisticKey("shared", "b"), withOverride(EMPTY_OPTIMISTIC, { unread: true, sessionId: "b" })],
    ]);
    const buckets = bucketSelectionForBulk([archivedSlice, liveSlice], (workspace) =>
      optimisticForRow(overlay, workspace),
    );
    expect(buckets.unarchivable.map((w) => w.sessions[0]!.id)).toEqual(["a"]);
    expect(buckets.archivable.map((w) => w.sessions[0]!.id)).toEqual(["b"]);
    expect(buckets.snoozable.map((w) => w.sessions[0]!.id)).toEqual(["b"]);
  });
});
