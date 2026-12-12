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

it("keeps the tallest window per width, read with no keyboard possible and never past the screen", () => {
  Object.defineProperty(screen, "width", { configurable: true, value: 402 });
  Object.defineProperty(screen, "height", { configurable: true, value: 874 });
  // A window under an opaque status bar, shorter than the screen.
  resizeTo(402, 820);
  uninstall = installIosWindowHeight(true);
  expect(pinned()).toBe("820px");

  // The keyboard leaves the window short, and it stays short once the input lets go.
  const input = document.createElement("textarea");
  document.body.appendChild(input);
  input.focus();
  resizeTo(402, 766);
  input.blur();
  expect(pinned()).toBe("820px");
  expect(appWindowHeight()).toBe(820);

  // A reading taken while an input could hold a keyboard up is not remembered.
  input.focus();
  resizeTo(402, 874);
  resizeTo(402, 766);
  input.blur();
  expect(pinned()).toBe("820px");

  // Landscape has a tallest window of its own.
  resizeTo(874, 402);
  expect(pinned()).toBe("402px");
  resizeTo(402, 766);
  expect(pinned()).toBe("820px");

  // A reading taller than the screen is not kept past it.
  resizeTo(402, 950);
  resizeTo(402, 766);
  expect(pinned()).toBe("874px");
});

it("does nothing outside an installed iPhone app", () => {
  resizeTo(402, 874);
  uninstall = installIosWindowHeight(false);
  expect(pinned()).toBe("");
});
