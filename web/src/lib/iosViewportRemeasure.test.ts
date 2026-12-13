// @vitest-environment jsdom

import { afterEach, beforeEach, expect, it, vi } from "vitest";

const reportError = vi.hoisted(() => vi.fn());
vi.mock("./logger", () => ({ reportError }));

import { SETTLE_MS, installIosViewportRemeasure } from "./iosViewportRemeasure";

let frames = new Map<number, FrameRequestCallback>();
let frameId = 0;
const runFrame = () => {
  const due = [...frames.values()];
  frames = new Map();
  for (const cb of due) cb(0);
};

/** The visible viewport's height; iOS shrinks only this one for the keyboard. */
let visibleHeight = 874;
function setWindow(width: number, height: number, keyboard = 0) {
  Object.defineProperty(window, "innerWidth", { configurable: true, value: width });
  Object.defineProperty(window, "innerHeight", { configurable: true, value: height });
  visibleHeight = height - keyboard;
  window.dispatchEvent(new Event("resize"));
}

const messages = () => reportError.mock.calls.map(([message]) => message as string);
const htmlHeight = () => document.documentElement.style.height;

function focusEditable() {
  const input = document.createElement("textarea");
  document.body.appendChild(input);
  input.focus();
  return input;
}

/** A return to the app: the settled check collapses `<html>`, two frames restore it, then the outcome is read. */
function returnToApp() {
  window.dispatchEvent(new Event("pageshow"));
  vi.advanceTimersByTime(SETTLE_MS);
  const collapsed = htmlHeight();
  runFrame();
  runFrame();
  const restored = htmlHeight();
  vi.advanceTimersByTime(SETTLE_MS);
  return { collapsed, restored };
}

let uninstall = () => {};
beforeEach(() => {
  vi.useFakeTimers();
  frames = new Map();
  vi.spyOn(window, "requestAnimationFrame").mockImplementation((cb) => {
    frames.set(++frameId, cb);
    return frameId;
  });
  vi.spyOn(window, "cancelAnimationFrame").mockImplementation((id) => void frames.delete(id));
  Object.defineProperty(window, "visualViewport", {
    configurable: true,
    value: Object.defineProperty(new EventTarget(), "height", { get: () => visibleHeight }),
  });
  Object.defineProperty(screen, "width", { configurable: true, value: 402 });
  Object.defineProperty(screen, "height", { configurable: true, value: 874 });
  setWindow(402, 874);
  reportError.mockClear();
});
afterEach(() => {
  uninstall();
  vi.useRealTimers();
  vi.restoreAllMocks();
  // @ts-expect-error cleanup
  delete window.visualViewport;
  document.body.innerHTML = "";
});

it("collapses the document for two frames when the keyboard leaves the window short, and logs the outcome", () => {
  uninstall = installIosViewportRemeasure(true);

  // Still the whole window after the keyboard: nothing to do.
  const input = focusEditable();
  input.blur();
  vi.advanceTimersByTime(SETTLE_MS);
  expect(htmlHeight()).toBe("");

  // Short after the keyboard.
  input.focus();
  setWindow(402, 812, 300);
  setWindow(402, 812);
  input.blur();
  vi.advanceTimersByTime(SETTLE_MS);
  expect(htmlHeight()).toBe("0px");
  runFrame();
  expect(htmlHeight()).toBe("0px");
  runFrame();
  expect(htmlHeight()).toBe("");
  // WebKit measures again and the window comes back.
  setWindow(402, 874);
  vi.advanceTimersByTime(SETTLE_MS);
  expect(messages()).toEqual(["remeasure on focusout: height 812 -> 874, tallest 874, 402x874 screen 402x874"]);

  // A focus that moves on to another field with its keyboard up leaves the window alone.
  reportError.mockClear();
  input.focus();
  setWindow(402, 812, 300);
  focusEditable();
  vi.advanceTimersByTime(SETTLE_MS);
  expect(htmlHeight()).toBe("");
  expect(messages()).toEqual([]);
});

it("remeasures on every return to the app, logging the launch once and a window that stays short", () => {
  uninstall = installIosViewportRemeasure(true);
  expect(returnToApp()).toEqual({ collapsed: "0px", restored: "" });
  expect(messages()).toEqual([expect.stringMatching(/^launch 402x874 screen 402x874 safe top 0 nav /)]);

  // A whole window is still nudged, in case the tallest seen was itself short, but logs nothing.
  reportError.mockClear();
  expect(returnToApp()).toEqual({ collapsed: "0px", restored: "" });
  expect(messages()).toEqual([]);

  // Short with nothing focused, as iOS can leave it across a suspension; the nudge does not bring it back here.
  setWindow(402, 812);
  returnToApp();
  expect(messages()).toEqual(["remeasure on pageshow: height 812 -> 812, tallest 874, 402x812 screen 402x874"]);
});

it("remeasures on a return with an input still focused but no keyboard, as iOS leaves it after an app switch", () => {
  uninstall = installIosViewportRemeasure(true);
  returnToApp();
  reportError.mockClear();
  focusEditable();
  setWindow(402, 812);
  expect(returnToApp()).toEqual({ collapsed: "0px", restored: "" });
  expect(messages()).toEqual(["remeasure on pageshow: height 812 -> 812, tallest 874, 402x812 screen 402x874"]);

  // With the keyboard up, the return leaves the window alone.
  reportError.mockClear();
  setWindow(402, 812, 300);
  expect(returnToApp().collapsed).toBe("");
  expect(messages()).toEqual([]);
});

it("keeps a return's remeasure through a focusout, and drops an outcome a focus change could explain", () => {
  uninstall = installIosViewportRemeasure(true);
  returnToApp();
  reportError.mockClear();

  // A field blurs while the return's check is pending: the return still remeasures a whole window.
  const input = focusEditable();
  window.dispatchEvent(new Event("pageshow"));
  input.blur();
  vi.advanceTimersByTime(SETTLE_MS);
  expect(htmlHeight()).toBe("0px");
  runFrame();
  runFrame();
  vi.advanceTimersByTime(SETTLE_MS);

  // A field takes focus and lets go while an outcome is pending: that outcome is dropped, and the blur measures anew.
  setWindow(402, 812);
  window.dispatchEvent(new Event("pageshow"));
  vi.advanceTimersByTime(SETTLE_MS);
  runFrame();
  runFrame();
  input.focus();
  input.blur();
  vi.advanceTimersByTime(SETTLE_MS);
  expect(htmlHeight()).toBe("0px");
  runFrame();
  runFrame();
  vi.advanceTimersByTime(SETTLE_MS);
  expect(messages()).toEqual(["remeasure on focusout: height 812 -> 812, tallest 874, 402x812 screen 402x874"]);
});

it("lets go of the document when the app is hidden mid-collapse", () => {
  uninstall = installIosViewportRemeasure(true);
  window.dispatchEvent(new Event("pageshow"));
  vi.advanceTimersByTime(SETTLE_MS);
  expect(htmlHeight()).toBe("0px");
  Object.defineProperty(document, "visibilityState", { configurable: true, value: "hidden" });
  document.dispatchEvent(new Event("visibilitychange"));
  expect(htmlHeight()).toBe("");
  Object.defineProperty(document, "visibilityState", { configurable: true, value: "visible" });
  runFrame();
  runFrame();
  vi.advanceTimersByTime(SETTLE_MS);
  expect(messages().filter((m) => m.startsWith("remeasure"))).toEqual([]);
});

it("does nothing outside an installed iPhone app", () => {
  uninstall = installIosViewportRemeasure(false);
  window.dispatchEvent(new Event("pageshow"));
  vi.advanceTimersByTime(SETTLE_MS);
  expect(htmlHeight()).toBe("");
  expect(reportError).not.toHaveBeenCalled();
});
