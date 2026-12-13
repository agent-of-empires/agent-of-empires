// @vitest-environment jsdom

import { afterEach, beforeEach, expect, test, vi } from "vitest";

vi.mock("./logger", () => ({ reportError: vi.fn() }));
vi.mock("./toastBus", () => ({ reportInfo: vi.fn() }));

import { reportError } from "./logger";
import { CHECK_DELAY_MS, REINSTALL_NOTICE, hasTranslucentBand, warnOfStaleIosInstall } from "./staleIosInstall";
import { reportInfo } from "./toastBus";

// iPhone 16 Pro: a 402x874 screen with a 62pt status bar.
const screen = { screenWidth: 402, screenHeight: 874 };

test.each([
  ["translucent install, window short by the bar", { safeTop: 62, innerWidth: 402, innerHeight: 812 }, true],
  ["translucent install, full window", { safeTop: 62, innerWidth: 402, innerHeight: 874 }, false],
  ["black status bar, window below the bar", { safeTop: 0, innerWidth: 402, innerHeight: 812 }, false],
  ["landscape", { safeTop: 0, innerWidth: 874, innerHeight: 402 }, false],
])("%s", (_, reading, expected) => {
  expect(hasTranslucentBand({ ...reading, ...screen })).toBe(expected);
});

beforeEach(() => {
  vi.useFakeTimers();
  vi.mocked(reportInfo).mockClear();
  vi.mocked(reportError).mockClear();
});
afterEach(() => vi.useRealTimers());

test("an iPhone app with the band is told once, after launch settles, to re-add itself", () => {
  const read = vi.fn(() => ({ safeTop: 62, innerWidth: 402, innerHeight: 812, ...screen }));
  warnOfStaleIosInstall(true, read);
  vi.advanceTimersByTime(CHECK_DELAY_MS - 1);
  expect(read).not.toHaveBeenCalled();
  vi.advanceTimersByTime(1);
  expect(reportInfo).toHaveBeenCalledExactlyOnceWith(REINSTALL_NOTICE);
  expect(reportError).toHaveBeenCalledWith(expect.stringContaining("window 402x812, screen 402x874, safe top 62"), {
    level: "warn",
    target: "viewport.install",
  });
});

test("a landscape launch is read again once the app is upright", () => {
  let reading = { safeTop: 0, innerWidth: 874, innerHeight: 402, ...screen };
  const read = vi.fn(() => reading);
  warnOfStaleIosInstall(true, read);
  vi.advanceTimersByTime(CHECK_DELAY_MS);
  expect(reportInfo).not.toHaveBeenCalled();
  reading = { safeTop: 62, innerWidth: 402, innerHeight: 812, ...screen };
  window.dispatchEvent(new Event("resize"));
  vi.advanceTimersByTime(CHECK_DELAY_MS);
  expect(reportInfo).toHaveBeenCalledExactlyOnceWith(REINSTALL_NOTICE);
  window.dispatchEvent(new Event("resize"));
  vi.advanceTimersByTime(CHECK_DELAY_MS);
  expect(read).toHaveBeenCalledTimes(2);
});

test("nothing is shown below an opaque bar, outside an iPhone app, or once uninstalled", () => {
  warnOfStaleIosInstall(true, () => ({ safeTop: 0, innerWidth: 402, innerHeight: 812, ...screen }));
  const band = vi.fn(() => ({ safeTop: 62, innerWidth: 402, innerHeight: 812, ...screen }));
  warnOfStaleIosInstall(false, band);
  warnOfStaleIosInstall(true, band)();
  vi.advanceTimersByTime(CHECK_DELAY_MS);
  expect(band).not.toHaveBeenCalled();
  expect(reportInfo).not.toHaveBeenCalled();
  expect(reportError).toHaveBeenCalledExactlyOnceWith("launch: window 402x812, screen 402x874, safe top 0", {
    level: "info",
    target: "viewport.install",
  });
});
