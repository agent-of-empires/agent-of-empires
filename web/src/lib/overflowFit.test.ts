import { expect, it } from "vitest";
import { fitCount, naturalWidth } from "./overflowFit";

it("fits leading items and leaves room for the more control only when something is left out", () => {
  const cases: { widths: number[]; avail: number; want: number }[] = [
    { widths: [], avail: 0, want: 0 },
    // 30 + 6 + 40 = 76 fits exactly, so no more control is needed.
    { widths: [30, 40], avail: 76, want: 2 },
    { widths: [30, 40], avail: 75.6, want: 2 },
    // One short: 30 + gap + more (32) = 68 fits, the 40 moves out.
    { widths: [30, 40], avail: 75, want: 1 },
    { widths: [30, 40], avail: 67, want: 0 },
    // An empty item costs nothing, in either place.
    { widths: [30, 0, 40], avail: 76, want: 3 },
    { widths: [0, 30, 40], avail: 68, want: 2 },
  ];
  for (const { widths, avail, want } of cases) {
    expect(fitCount(widths, avail, 6, 32), JSON.stringify({ widths, avail })).toBe(want);
  }
  expect(naturalWidth([30, 0, 40], 6)).toBe(76);
});
