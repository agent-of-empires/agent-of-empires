import { describe, expect, it } from "vitest";

import {
  EMPTY_OPTIMISTIC,
  optimisticKey,
  reconcileOptimistic,
  withOverride,
  type OptimisticTriage,
} from "../sidebarOptimistic";
import type { SessionResponse, Workspace } from "../types";

function ws(id: string, sessions: Partial<SessionResponse>[]): Workspace {
  return {
    id,
    branch: null,
    projectPath: "/p",
    displayName: id,
    agents: ["claude"],
    primaryAgent: "claude",
    status: "idle",
    sessions: sessions as SessionResponse[],
  };
}

function override(over: Partial<OptimisticTriage>): OptimisticTriage {
  return withOverride(EMPTY_OPTIMISTIC, over);
}

describe("reconcileOptimistic", () => {
  it("drops an override once the server catches up, and keeps it until then", () => {
    const key = optimisticKey("w", null);
    const cases: [string, Partial<OptimisticTriage>, Workspace, boolean][] = [
      ["pin caught up", { pinned: true }, ws("w", [{ pinned_at: "t" }]), false],
      ["pin pending", { pinned: true }, ws("w", [{ pinned_at: null }]), true],
      ["unsnooze caught up", { snoozedUntil: null }, ws("w", [{ snoozed_until: null }]), false],
      // 30s skew is within the 2min tolerance.
      [
        "snooze within tolerance",
        { snoozedUntil: "2099-01-01T00:00:00.000Z" },
        ws("w", [{ snoozed_until: "2099-01-01T00:00:30.000Z" }]),
        false,
      ],
      ["workspace vanished", { archived: true }, ws("other", [{}]), true],
      ["mark-read caught up", { unread: false }, ws("w", [{ unread: false }]), false],
      ["mark-unread pending", { unread: true }, ws("w", [{ unread: false }]), true],
      ["mark-unread caught up", { unread: true }, ws("w", [{ unread: true }]), false],
    ];
    for (const [name, over, tree, kept] of cases) {
      expect(reconcileOptimistic(new Map([[key, override(over)]]), [tree]).has(key), name).toBe(kept);
    }
  });

  it("clears an archive override when its own session catches up, even if a sibling stays archived", () => {
    const key = optimisticKey("w", "a");
    const pending = new Map([[key, override({ archived: false, sessionId: "a" })]]);
    const stillArchived = ws("w", [
      { id: "a", archived_at: "t" },
      { id: "b", archived_at: "t" },
    ]);
    expect(reconcileOptimistic(pending, [stillArchived]).get(key)?.archived).toBe(false);
    const unarchivedA = ws("w", [
      { id: "a", archived_at: null },
      { id: "b", archived_at: "t" },
    ]);
    expect(reconcileOptimistic(pending, [unarchivedA]).has(key)).toBe(false);
  });
});
