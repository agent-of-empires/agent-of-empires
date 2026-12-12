// @vitest-environment jsdom

import { afterEach, beforeEach, expect, it, vi } from "vitest";

const reportError = vi.hoisted(() => vi.fn());
vi.mock("./logger", () => ({ reportError }));

import { SETTLE_MS, installIosViewportRemeasure } from "./iosViewportRemeasure";

let frames: FrameRequestCallback[] = [];
const runFrame = () => {
  const due = frames;
  frames = [];
  for (const cb of due) cb(0);
};

function setWindow(width: number, height: number) {
  Object.defineProperty(window, "innerWidth", { configurable: true, value: width });
  Object.defineProperty(window, "innerHeight", { configurable: true, value: height });
  window.dispatchEvent(new Event("resize"));
}

const messages = () => reportError.mock.calls.map(([message]) => message as string);
const htmlHeight = () => document.documentElement.style.height;

let uninstall = () => {};
beforeEach(() => {
  vi.useFakeTimers();
  frames = [];
  vi.spyOn(window, "requestAnimationFrame").mockImplementation((cb) => frames.push(cb));
  vi.spyOn(window, "cancelAnimationFrame").mockImplementation(() => {});
  Object.defineProperty(screen, "width", { configurable: true, value: 402 });
  Object.defineProperty(screen, "height", { configurable: true, value: 874 });
  setWindow(402, 874);
  reportError.mockClear();
});
afterEach(() => {
  uninstall();
  vi.useRealTimers();
  vi.restoreAllMocks();
  document.body.innerHTML = "";
});

it("collapses the document for two frames when the keyboard leaves the window short, and logs the outcome", () => {
  uninstall = installIosViewportRemeasure(true);
  const input = document.createElement("textarea");
  document.body.appendChild(input);

  // Still the whole window after the keyboard: nothing to do.
  input.focus();
  input.blur();
  vi.advanceTimersByTime(SETTLE_MS);
  expect(htmlHeight()).toBe("");

  // Short after the keyboard.
  input.focus();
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

  // A focus that moves on to another field keeps its keyboard, so the window is left alone.
  reportError.mockClear();
  input.focus();
  setWindow(402, 812);
  const next = document.createElement("input");
  document.body.appendChild(next);
  next.focus();
  vi.advanceTimersByTime(SETTLE_MS);
  expect(htmlHeight()).toBe("");
  expect(messages()).toEqual([]);
});

it("remeasures on every return to the app, logging the launch once and a window that stays short", () => {
  uninstall = installIosViewportRemeasure(true);
  const resume = () => {
    window.dispatchEvent(new Event("pageshow"));
    vi.advanceTimersByTime(SETTLE_MS);
    runFrame();
    runFrame();
    vi.advanceTimersByTime(SETTLE_MS);
  };
  resume();
  expect(messages()).toEqual([expect.stringMatching(/^launch 402x874 screen 402x874 safe top 0 nav /)]);

  reportError.mockClear();
  resume();
  expect(messages()).toEqual([]);

  // Short with nothing focused, as iOS can leave it across a suspension; the nudge does not bring it back here.
  setWindow(402, 812);
  resume();
  expect(messages()).toEqual(["remeasure on pageshow: height 812 -> 812, tallest 874, 402x812 screen 402x874"]);
  expect(htmlHeight()).toBe("");
});

it("logs no outcome a keyboard could explain, and lets go of the document when the app is hidden", () => {
  uninstall = installIosViewportRemeasure(true);
  window.dispatchEvent(new Event("pageshow"));
  vi.advanceTimersByTime(SETTLE_MS);
  runFrame();
  runFrame();
  vi.advanceTimersByTime(SETTLE_MS);
  reportError.mockClear();

  // A keyboard opens before the outcome is read.
  setWindow(402, 812);
  window.dispatchEvent(new Event("pageshow"));
  vi.advanceTimersByTime(SETTLE_MS);
  runFrame();
  runFrame();
  const input = document.createElement("textarea");
  document.body.appendChild(input);
  input.focus();
  vi.advanceTimersByTime(SETTLE_MS);
  expect(messages()).toEqual([]);
  input.blur();

  // Hidden mid-collapse, with no frames to restore it.
  window.dispatchEvent(new Event("pageshow"));
  vi.advanceTimersByTime(SETTLE_MS);
  expect(htmlHeight()).toBe("0px");
  Object.defineProperty(document, "visibilityState", { configurable: true, value: "hidden" });
  document.dispatchEvent(new Event("visibilitychange"));
  expect(htmlHeight()).toBe("");
  Object.defineProperty(document, "visibilityState", { configurable: true, value: "visible" });
});

it("does nothing outside an installed iPhone app", () => {
  uninstall = installIosViewportRemeasure(false);
  window.dispatchEvent(new Event("pageshow"));
  vi.advanceTimersByTime(SETTLE_MS);
  expect(htmlHeight()).toBe("");
  expect(reportError).not.toHaveBeenCalled();
});
