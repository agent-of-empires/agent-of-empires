import { describe, expect, it } from "vitest";

import type { ActivityRow } from "./acpTypes";
import {
  DEFAULT_HISTORY_WINDOW,
  growHistoryWindow,
  historyWindow,
  historyWindowStart,
  clearHistoryProjection,
  lastClearIndex,
} from "./acpHistoryWindow";

function row(kind: ActivityRow["kind"], i: number): ActivityRow {
  return { id: `${kind}-${i}`, kind, text: `${kind} ${i}` };
}

function transcript(turns: number, perTurn: number): ActivityRow[] {
  const rows: ActivityRow[] = [];
  for (let t = 0; t < turns; t += 1) {
    rows.push(row("user_prompt", t));
    for (let r = 0; r < perTurn; r += 1) rows.push(row("message", t * 100 + r));
  }
  return rows;
}

function toolRow(id: string, parentId?: string): ActivityRow {
  return {
    id,
    kind: "tool_start",
    text: id,
    tool: {
      id,
      name: id,
      kind: "other",
      args_preview: "{}",
      started_at: "",
      parent_tool_call_id: parentId,
    },
  };
}

function subagentTranscript(lead: number, children: number, parentChain: string[] = ["task1"]): ActivityRow[] {
  const rows: ActivityRow[] = [row("user_prompt", 0)];
  for (let i = 0; i < lead; i += 1) rows.push(row("tool_complete", i));
  for (let p = 0; p < parentChain.length; p += 1) {
    rows.push(toolRow(parentChain[p]!, p === 0 ? undefined : parentChain[p - 1]!));
  }
  const leafParent = parentChain[parentChain.length - 1]!;
  for (let c = 0; c < children; c += 1) rows.push(toolRow(`child-${c}`, leafParent));
  return rows;
}

describe("certified clear history projection", () => {
  it("folds overlapping clears by actual seq while retaining resources and local rows exactly once", () => {
    const rows: ActivityRow[] = [
      { ...row("message", 1), seq: 1 },
      { ...row("message", 2), seq: 2 },
      { ...row("tool_start", 3), seq: 3 },
      { ...row("session_cleared", 4), seq: 4, clearAfterSeq: 1 },
      { ...row("user_prompt", 5), seq: 5 },
      { ...row("message", 6), seq: 6 },
      { ...row("session_cleared", 7), seq: 7, clearAfterSeq: 4 },
      row("user_prompt", 8),
    ];
    const projected = clearHistoryProjection(rows);
    const latestClear = lastClearIndex(projected);
    const firstClear = projected.findIndex((entry) => entry.id === "session_cleared-4");
    expect(projected.slice(0, firstClear).map((entry) => entry.text)).toEqual(["message 1"]);
    expect(projected.slice(firstClear + 1, latestClear).map((entry) => entry.text)).toEqual([
      "message 2",
      "tool_start 3",
    ]);
    expect(projected.slice(latestClear + 1).map((entry) => entry.text)).toEqual([
      "user_prompt 5",
      "message 6",
      "user_prompt 8",
    ]);
    expect(new Set(projected.map((entry) => entry.id))).toEqual(new Set(rows.map((entry) => entry.id)));
    expect(projected).toHaveLength(rows.length);
    expect(lastClearIndex(rows)).toBe(4);
    expect(clearHistoryProjection(projected)).toEqual(projected);
    expect(historyWindow(rows, 4, false)).toEqual({ start: 5, canLoadEarlier: true });
    expect(historyWindow(rows, 100, false)).toEqual({ start: 0, canLoadEarlier: false });
    expect(historyWindow(rows, 4, true)).toEqual({ start: 5, canLoadEarlier: true });
    expect(rows[3]!.id).toBe("session_cleared-4");
  });
});

describe("historyWindowStart", () => {
  const hugeTurn = () => [row("user_prompt", 0), ...Array.from({ length: 500 }, (_, i) => row("tool_complete", i))];
  const diffTurn = () => {
    const rows = Array.from({ length: 40 }, (_, i) => row("message", i));
    rows[35] = row("user_diff_comments", 35);
    return rows;
  };

  it.each<[string, () => ActivityRow[], number, number]>([
    ["everything fits", () => transcript(2, 3), DEFAULT_HISTORY_WINDOW, 0],
    ["exactly fits", () => transcript(2, 3), 8, 0],
    ["the window exceeds the transcript", () => transcript(5, 5), 1000, 0],
    ["a zero window", () => transcript(10, 10), 0, 0],
    ["a negative window", () => transcript(10, 10), -5, 0],
    ["snaps forward to a user turn", () => transcript(10, 10), 30, 88],
    ["hard-cuts one huge turn", hugeTurn, 150, 351],
    ["treats diff comments as a boundary", diffTurn, 10, 35],
    ["pulls back to a Task parent (#2313)", () => subagentTranscript(100, 50), 40, 101],
    ["keeps a cut on the Task parent", () => subagentTranscript(100, 50), 51, 101],
    ["walks a nested parent chain", () => subagentTranscript(100, 49, ["task1", "task2"]), 40, 101],
  ])("%s", (_name, rows, visible, expected) => {
    expect(historyWindowStart(rows(), visible)).toBe(expected);
  });
});

describe("growHistoryWindow", () => {
  function countReads(rows: ActivityRow[]): { rows: ActivityRow[]; reads: () => number } {
    let reads = 0;
    const get = (target: ActivityRow[], key: string | symbol) => {
      if (typeof key === "string" && /^\d+$/.test(key)) reads += 1;
      return Reflect.get(target, key);
    };
    return { rows: new Proxy(rows, { get }), reads: () => reads };
  }

  it.each<[string, () => ActivityRow[], number]>([
    ["turn", () => [...transcript(2, 30_000), row("user_prompt", 2)], 30_001],
    ["sub-agent without a loaded prompt", () => subagentTranscript(200, 30_000).slice(1), 51],
  ])("crosses a 30,000-row %s in one click without rereading it", (_name, build, expected) => {
    const rows = build();
    const start = historyWindowStart(rows, DEFAULT_HISTORY_WINDOW);
    const counted = countReads(rows);
    const grown = growHistoryWindow(counted.rows, DEFAULT_HISTORY_WINDOW, start);

    expect(historyWindowStart(rows, grown)).toBe(expected);
    expect(counted.reads()).toBeLessThanOrEqual(2 * rows.length);
  });
});
