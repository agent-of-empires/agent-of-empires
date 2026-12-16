import { describe, expect, it } from "vitest";
import { exceedsTouchSlop, LONG_PRESS_SLOP_PX } from "../longPress";

describe("exceedsTouchSlop (#2232)", () => {
  const start = { x: 100, y: 100 };

  it("tolerates normal finger jitter under the slop so the long-press survives", () => {
    expect(exceedsTouchSlop(start, { x: 103, y: 98 })).toBe(false);
    expect(exceedsTouchSlop(start, { x: 95, y: 104 })).toBe(false);
  });

  it("cancels once a deliberate drag passes the slop", () => {
    expect(exceedsTouchSlop(start, { x: 100 + LONG_PRESS_SLOP_PX + 1, y: 100 })).toBe(true);
    expect(exceedsTouchSlop(start, { x: 140, y: 100 })).toBe(true);
    expect(exceedsTouchSlop(start, { x: 100, y: 60 })).toBe(true);
  });
});
