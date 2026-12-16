// @vitest-environment jsdom

import { afterEach, describe, expect, it } from "vitest";
import { renderHook, act } from "@testing-library/react";

import type { ActivityRow } from "../../lib/acpTypes";
import { DEFAULT_HISTORY_WINDOW } from "../../lib/acpHistoryWindow";
import { useHistoryWindow } from "../useHistoryWindow";
import { useWebSettings } from "../useWebSettings";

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

  it("uses the configured window on open and ignores later setting changes for the open session", () => {
    window.localStorage.setItem("aoe-web-settings", JSON.stringify({ structuredHistoryWindow: 50 }));
    const activity = transcript(100, 1);
    const { result } = renderHook(() => ({
      view: useHistoryWindow("s1", activity, false),
      web: useWebSettings(),
    }));
    expect(result.current.view.windowedActivity).toHaveLength(50);

    act(() => result.current.web.update({ structuredHistoryWindow: 1000 }));
    expect(result.current.view.windowedActivity).toHaveLength(50);
  });
});
