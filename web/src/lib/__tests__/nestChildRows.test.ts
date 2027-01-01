import { describe, expect, it } from "vitest";
import { nestChildRows, type SidebarWorkspaceView } from "../sidebarGroups";
import type { SessionResponse } from "../types";
import { session, workspace } from "../../hooks/__tests__/fixtures";

const view = (id: string, parent?: string, extra: Partial<SessionResponse> = {}): SidebarWorkspaceView => ({
  key: id,
  workspace: workspace(id, "/repo", [session({ id, parent_session_id: parent ?? null, ...extra })]),
});
const shape = (views: SidebarWorkspaceView[], rollUp = false) =>
  nestChildRows(views, rollUp).map((v) => [v.key, v.depth ?? 0]);
const pinned = { pinned_at: "2026-12-17T00:00:00Z" };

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

  it("keeps an unpinned child of a pinned parent below every pinned row", () => {
    expect(
      shape([view("pinnedA", undefined, pinned), view("pinnedB", undefined, pinned), view("child", "pinnedA")]),
    ).toEqual([
      ["pinnedA", 0],
      ["pinnedB", 0],
      ["child", 0],
    ]);
  });

  it("lifts a parent to its best child's place with rollUp, and only then", () => {
    // Sorted as Last activity sorts: the waiting child first, its quiet parent last.
    const rows = [view("waiting-child", "quiet"), view("busy"), view("quiet")];
    expect(shape(rows, true)).toEqual([
      ["quiet", 0],
      ["waiting-child", 1],
      ["busy", 0],
    ]);
    expect(shape(rows)).toEqual([
      ["busy", 0],
      ["quiet", 0],
      ["waiting-child", 1],
    ]);
  });

  it("puts a row back at its sorted place when nested again without its parent", () => {
    const ranked = (id: string, sortRank: number, parent?: string) => ({ ...view(id, parent), sortRank });
    // Name sort: a-match, b-match, z-parent. Nesting moved a-match under z-parent; a filter then drops z-parent.
    const nested = nestChildRows([ranked("a-match", 0, "z-parent"), ranked("b-match", 1), ranked("z-parent", 2)]);
    expect(shape(nested.filter((v) => v.key !== "z-parent"))).toEqual([
      ["a-match", 0],
      ["b-match", 0],
    ]);
  });
  it("names each child's parent row, and a filter that drops the parent drops the name too", () => {
    const nested = nestChildRows([view("c", "p"), view("p"), view("g", "c")]);
    expect(nested.map((v) => [v.key, v.parentKey])).toEqual([
      ["p", undefined],
      ["c", "p"],
      ["g", "c"],
    ]);
    expect(nestChildRows(nested.filter((v) => v.key !== "p")).map((v) => [v.key, v.depth ?? 0, v.parentKey])).toEqual([
      ["c", 0, undefined],
      ["g", 1, "c"],
    ]);
  });

  it("keeps a hidden row and a child of a hidden parent top level, since they list apart", () => {
    expect(
      shape([view("p"), view("h", "p", { hidden: true }), view("q", undefined, { hidden: true }), view("c", "q")]),
    ).toEqual([
      ["p", 0],
      ["h", 0],
      ["q", 0],
      ["c", 0],
    ]);
  });
  it("nests a row of several Sessions only when they all name the same parent", () => {
    const row = (id: string, ...parents: (string | null)[]): SidebarWorkspaceView => ({
      key: id,
      workspace: workspace(
        id,
        "/repo",
        parents.map((p, n) => session({ id: `${id}-${n}`, parent_session_id: p })),
      ),
    });
    expect(
      shape([row("p", null), row("mixed", null, "p-0"), row("reversed", "p-0", null), row("both", "p-0", "p-0")]),
    ).toEqual([
      ["p", 0],
      ["both", 1],
      ["mixed", 0],
      ["reversed", 0],
    ]);
  });
});
