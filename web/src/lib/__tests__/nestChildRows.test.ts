import { describe, expect, it } from "vitest";
import { nestChildRows, type SidebarWorkspaceView } from "../sidebarGroups";
import type { SessionResponse } from "../types";

const view = (id: string, parent?: string, extra: Partial<SessionResponse> = {}) =>
  ({
    key: id,
    workspace: { id, sessions: [{ id, parent_session_id: parent ?? null, ...extra }] },
  }) as unknown as SidebarWorkspaceView;
const shape = (views: SidebarWorkspaceView[]) => nestChildRows(views).map((v) => [v.key, v.depth ?? 0]);

describe("nestChildRows", () => {
  it("puts children under their parent, in list order, at every level", () => {
    expect(shape([view("c2", "p"), view("other"), view("g", "c1"), view("p"), view("c1", "p")])).toEqual([
      ["other", 0],
      ["p", 0],
      ["c2", 1],
      ["c1", 1],
      ["g", 2],
    ]);
  });

  it("keeps a child top level when its parent is absent or trashed", () => {
    expect(
      shape([view("a", "elsewhere"), view("p", undefined, { trashed_at: "2026-12-17T00:00:00Z" }), view("b", "p")]),
    ).toEqual([
      ["a", 0],
      ["p", 0],
      ["b", 0],
    ]);
  });

  it("keeps a pinned child top level and never drops a cycle", () => {
    expect(
      shape([view("x", "p", { pinned_at: "2026-12-17T00:00:00Z" }), view("p"), view("a", "b"), view("b", "a")]),
    ).toEqual([
      ["x", 0],
      ["p", 0],
      ["a", 0],
      ["b", 1],
    ]);
  });
});
