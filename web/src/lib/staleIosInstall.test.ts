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

/** The CSS support of iOS 26, or of an older one. */
const useIOS = (version: 18 | 26) =>
  vi.stubGlobal("CSS", { supports: (property: string) => version >= 26 || property !== "anchor-name" });

beforeEach(() => {
  vi.useFakeTimers();
  localStorage.clear();
  useIOS(26);
});
afterEach(() => {
  vi.useRealTimers();
  vi.unstubAllGlobals();
});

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

it("says nothing of the strip where iOS can't colour it, until an update to iOS 26", () => {
  useTheme("light");
  useIOS(18);
  expect(launch()).toEqual([]);
  expect(launch(true, translucent), "the gap is there on any iOS").toEqual([REINSTALL_NOTICE]);

  localStorage.removeItem(INSTALL_KEY);
  vi.stubGlobal("CSS", undefined);
  expect(launch(), "can't be told").toEqual([]);
  useIOS(26);
  expect(launch()).toEqual([STRIP_NOTICE]);
});

it("keeps telling a translucent install about its gap, and then not about the strip", () => {
  useTheme("light");
  expect(launch(true, translucent)).toEqual([REINSTALL_NOTICE]);
  expect(launch(true, translucent)).toEqual([REINSTALL_NOTICE]);
  expect(launch(), "re-added, should iOS keep its storage").toEqual([]);
});
