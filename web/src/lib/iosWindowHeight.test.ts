// @vitest-environment jsdom

import { afterEach, expect, it } from "vitest";
import { appWindowHeight, installIosWindowHeight } from "./iosWindowHeight";

function resizeTo(width: number, height: number) {
  Object.defineProperty(window, "innerWidth", { configurable: true, value: width });
  Object.defineProperty(window, "innerHeight", { configurable: true, value: height });
  window.dispatchEvent(new Event("resize"));
}

const pinned = () => document.documentElement.style.getPropertyValue("--ios-window-height");

let uninstall = () => {};
afterEach(() => {
  uninstall();
  document.body.innerHTML = "";
});

it("keeps the tallest screen-wide window per width, read with no keyboard possible", () => {
  Object.defineProperty(screen, "width", { configurable: true, value: 402 });
  Object.defineProperty(screen, "height", { configurable: true, value: 874 });
  resizeTo(402, 874);
  uninstall = installIosWindowHeight(true);
  expect(pinned()).toBe("874px");

  // The keyboard leaves the window short, and it stays short once the input lets go.
  const input = document.createElement("textarea");
  document.body.appendChild(input);
  input.focus();
  resizeTo(402, 812);
  input.blur();
  expect(pinned()).toBe("874px");
  expect(appWindowHeight()).toBe(874);

  // A reading taken while an input could hold a keyboard up is not remembered.
  input.focus();
  resizeTo(402, 900);
  resizeTo(402, 812);
  input.blur();
  expect(pinned()).toBe("874px");

  // Landscape has a tallest window of its own.
  resizeTo(874, 402);
  expect(pinned()).toBe("402px");
  resizeTo(402, 812);
  expect(pinned()).toBe("874px");

  // A window narrower than the screen, as a resized iPad app, is left to `100%`.
  resizeTo(300, 600);
  expect(pinned()).toBe("");
  expect(appWindowHeight()).toBe(600);
});

it("does nothing outside an installed iOS app", () => {
  resizeTo(402, 874);
  uninstall = installIosWindowHeight(false);
  expect(pinned()).toBe("");
});
