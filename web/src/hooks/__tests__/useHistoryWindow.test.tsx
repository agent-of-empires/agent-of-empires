// @vitest-environment jsdom

import { afterEach, describe, expect, it } from "vitest";
import { renderHook, act } from "@testing-library/react";

import type { ActivityRow } from "../../lib/acpTypes";
import { DEFAULT_HISTORY_WINDOW } from "../../lib/acpHistoryWindow";
import { useHistoryWindow } from "../useHistoryWindow";

afterEach(() => window.localStorage.clear());

function transcript(turns: number, perTurn: number): ActivityRow[] {
  const rows: ActivityRow[] = [];
  for (let t = 0; t < turns; t += 1) {
    rows.push({ id: `u-${t}`, kind: "user_prompt", text: `prompt ${t}` });
    for (let r = 0; r < perTurn; r += 1) rows.push({ id: `m-${t}-${r}`, kind: "message", text: `msg ${t}.${r}` });
  }
  return rows;
}

/** One prompt followed by `extra` rows past the default window, so the turn alone overflows it. */
function longTurn(extra: number): ActivityRow[] {
  const rows: ActivityRow[] = [{ id: "u-0", kind: "user_prompt", text: "big question" }];
  for (let r = 0; r < DEFAULT_HISTORY_WINDOW + extra; r += 1) {
    rows.push({ id: `m-0-${r}`, kind: "message", text: `part ${r}` });
  }
  return rows;
}

const followUp: ActivityRow[] = [
  { id: "u-1", kind: "user_prompt", text: "follow-up" },
  { id: "m-1-0", kind: "message", text: "short answer" },
];

const render = (a: ActivityRow[], sid = "s1") =>
  renderHook(({ sid, a }: { sid: string; a: ActivityRow[] }) => useHistoryWindow(sid, a, false), {
    initialProps: { sid, a },
  });

describe("useHistoryWindow", () => {
  it("renders a short transcript whole, and windows a long one until loadEarlier shows it all", () => {
    const short = transcript(3, 1); // 6 rows
    const shortView = render(short).result;
    expect(shortView.current.windowedActivity).toHaveLength(short.length);
    expect(shortView.current.canLoadEarlier).toBe(false);

    const activity = transcript(100, 1); // 200 rows
    const { result } = render(activity);
    expect(result.current.windowedActivity.length).toBeLessThanOrEqual(DEFAULT_HISTORY_WINDOW);
    expect(result.current.canLoadEarlier).toBe(true);
    for (let i = 0; i < 5 && result.current.canLoadEarlier; i += 1) {
      act(() => result.current.loadEarlier());
    }
    expect(result.current.windowedActivity).toHaveLength(activity.length);
    expect(result.current.canLoadEarlier).toBe(false);
  });

  it.each<[string, ActivityRow[], string, boolean]>([
    ["the first loaded row", [], "t-0", false],
    ["an earlier user turn", transcript(80, 1).slice(0, -1), "u-6", true],
  ])("one loadEarlier crosses a 900-row turn to %s (#7942)", (_name, lead, firstId, canLoadEarlier) => {
    const thinking = Array.from({ length: 900 }, (_, i): ActivityRow => ({ id: `t-${i}`, kind: "thinking", text: "" }));
    const { result } = render([
      ...lead,
      ...thinking,
      { id: "u-last", kind: "user_prompt", text: "/compact" },
      { id: "c-0", kind: "compacted", text: "" },
      { id: "c-1", kind: "compaction_summary", text: "" },
    ]);
    expect(result.current.windowedActivity[0]!.id).toBe("u-last");

    act(() => result.current.loadEarlier());
    expect(result.current.windowedActivity[0]!.id).toBe(firstId);
    expect(result.current.canLoadEarlier).toBe(canLoadEarlier);
  });

  it("keeps a long retained turn together when a certified clear moves across the window boundary", () => {
    const [prompt, ...answer] = longTurn(1);
    const activity: ActivityRow[] = [
      { id: "earlier-prompt", kind: "user_prompt", text: "earlier", seq: 2 },
      { ...prompt!, id: "retained-prompt", seq: 3 },
      { id: "clear", kind: "session_cleared", text: "", seq: 4, clearAfterSeq: 2 },
      ...answer,
    ];
    const { result } = render(activity);

    expect(result.current.windowedActivity[0]?.id).toBe("retained-prompt");
    expect(result.current.windowedActivity.at(-1)?.id).toBe(answer.at(-1)?.id);
    expect(result.current.canLoadEarlier).toBe(true);

    act(() => result.current.loadEarlier());
    expect(result.current.windowedActivity.slice(0, 3).map((row) => row.id)).toEqual([
      "earlier-prompt",
      "clear",
      "retained-prompt",
    ]);
  });

  it("never snaps a long last turn forward when the next prompt lands (#3707)", () => {
    const long = longTurn(10);
    const { result, rerender } = render(long);
    expect(result.current.windowedActivity[0]!.id).toBe("u-0");
    expect(result.current.windowedActivity).toHaveLength(long.length);
    expect(result.current.canLoadEarlier).toBe(false);

    rerender({ sid: "s1", a: long.concat(followUp) });
    expect(result.current.windowedActivity[0]!.id).toBe("u-0");
    expect(result.current.windowedActivity.at(-1)!.id).toBe("m-1-0");
    expect(result.current.canLoadEarlier).toBe(false);
  });
});
