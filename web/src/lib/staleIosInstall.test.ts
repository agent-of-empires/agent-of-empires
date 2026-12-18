// @vitest-environment jsdom
//
// Which installed iPhone apps are told to re-add themselves, and that a new one never is.

import { afterEach, beforeEach, expect, it, vi } from "vitest";

vi.mock("./logger", () => ({ reportError: vi.fn() }));
vi.mock("./toastBus", () => ({ reportInfo: vi.fn(), reportStayingInfo: vi.fn() }));

import { CHECK_DELAY_MS, INSTALL_KEY, REINSTALL_NOTICE, STRIP_NOTICE, warnOfStaleIosInstall } from "./staleIosInstall";
import { setResolvedTheme, type ResolvedTheme } from "./theme";
import { reportInfo, reportStayingInfo } from "./toastBus";

// iPhone 16 Pro: a 402x874 screen with a 62pt status bar, which an opaque bar keeps out of the insets.
const opaque = { safeTop: 0, innerWidth: 402, innerHeight: 812, screenWidth: 402, screenHeight: 874 };
const translucent = { ...opaque, safeTop: 62 };

const useTheme = (appearance: ResolvedTheme["appearance"]) =>
  setResolvedTheme({
    name: appearance,
    source: "builtin",
    appearance,
    web: { cssVars: {} },
    terminal: { cssVars: {} },
    syntax: { shikiTheme: "" },
  });

/** The notices one launch shows. */
function launch(iPhoneApp = true, reading = opaque, inApp = () => {}): unknown[] {
  vi.clearAllMocks();
  const stop = warnOfStaleIosInstall(iPhoneApp, () => reading);
  inApp();
  vi.advanceTimersByTime(CHECK_DELAY_MS);
  stop();
  return [reportInfo, reportStayingInfo].flatMap((report) => vi.mocked(report).mock.calls.flat());
}

beforeEach(() => {
  vi.useFakeTimers();
  localStorage.clear();
});
afterEach(() => vi.useRealTimers());

it("tells an app added before the strip followed the theme once, from its first launch in a light theme", () => {
  useTheme("dark");
  expect(launch()).toEqual([]);
  useTheme("light");
  expect(launch()).toEqual([STRIP_NOTICE]);
  expect(reportStayingInfo).toHaveBeenCalledWith(STRIP_NOTICE);
  expect(launch()).toEqual([]);
});

it("never tells an app added since, whose storage starts empty or as a copy of Safari's", () => {
  expect(
    launch(true, opaque, () => useTheme("light")),
    "empty",
  ).toEqual([]);
  expect(launch(), "its next launch").toEqual([]);

  localStorage.removeItem(INSTALL_KEY);
  expect(launch(false), "the Safari tab it is added from").toEqual([]);
  expect(launch(), "a copy of that tab's storage").toEqual([]);
});

it("keeps telling a translucent install about its gap, and then not about the strip", () => {
  useTheme("light");
  expect(launch(true, translucent)).toEqual([REINSTALL_NOTICE]);
  expect(launch(true, translucent)).toEqual([REINSTALL_NOTICE]);
  expect(launch(), "re-added, should iOS keep its storage").toEqual([]);
});
