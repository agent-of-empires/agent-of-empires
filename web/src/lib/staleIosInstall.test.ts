// @vitest-environment jsdom

import { afterEach, beforeEach, expect, test, vi } from "vitest";

vi.mock("./logger", () => ({ reportError: vi.fn() }));
vi.mock("./toastBus", () => ({ reportInfo: vi.fn() }));

import { reportError } from "./logger";
import { CHECK_DELAY_MS, REINSTALL_NOTICE, warnOfStaleIosInstall } from "./staleIosInstall";
import { reportInfo } from "./toastBus";

// iPhone 16 Pro: a 402x874 screen with a 62pt status bar.
const screen = { screenWidth: 402, screenHeight: 874 };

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
