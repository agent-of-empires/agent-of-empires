import { expect, it } from "vitest";
import { fitTabs } from "../tabFit";

// Four tabs of 30, 50 more with their titles, 10 apart, and a "+N" of 40.
const tabs = Array.from({ length: 4 }, () => ({ short: 30, title: 50 }));
const opts = { gap: 10, more: 40, titles: true, menu: 0 };
const fit = (selected: number, avail: number, more: Partial<typeof opts> = {}) => {
  const { titles, shown } = fitTabs(tabs, selected, avail, { ...opts, ...more });
  return [titles, [...shown].sort()];
};

it("drops titles before tabs, then tabs from the end, and never the selected one", () => {
  expect(fit(1, 350)).toEqual([true, [0, 1, 2, 3]]);
  expect(fit(1, 349)).toEqual([false, [0, 1, 2, 3]]);
  expect(fit(1, 200)).toEqual([false, [0, 1, 2, 3]]);
  // The selected 80 and "+N" take 130 of it, each other tab 40.
  expect(fit(1, 199)).toEqual([false, [0, 1]]);
  expect(fit(3, 199)).toEqual([false, [0, 3]]);
  expect(fit(3, 169)).toEqual([false, [3]]);
  expect(fit(3, 20)).toEqual([false, [3]]);
});

it("needs no selected tab, and leaves room for a menu that is there regardless", () => {
  expect(fit(-1, 150)).toEqual([false, [0, 1, 2, 3]]);
  expect(fit(-1, 120)).toEqual([false, [0, 1]]);
  expect(fit(1, 399, { menu: 40 })).toEqual([false, [0, 1, 2, 3]]);
  expect(fit(1, 400, { menu: 40 })).toEqual([true, [0, 1, 2, 3]]);
  expect(fit(1, 1000, { titles: false })).toEqual([false, [0, 1, 2, 3]]);
});
