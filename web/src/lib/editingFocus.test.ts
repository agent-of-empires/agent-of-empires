// @vitest-environment jsdom

import { describe, expect, it } from "vitest";
import { markIosStandalone, raisesKeyboard } from "./editingFocus";

describe("raisesKeyboard", () => {
  it.each([
    ["<textarea></textarea>", true],
    ["<input>", true],
    ['<input type="search">', true],
    ['<input type="checkbox">', false],
    ['<button type="button"></button>', false],
    ['<div contenteditable="true"></div>', true],
    ["<div></div>", false],
  ])("%s -> %s", (html, expected) => {
    document.body.innerHTML = html;
    const el = document.body.firstElementChild!;
    // jsdom does not compute isContentEditable.
    if (el.getAttribute("contenteditable") === "true") Object.defineProperty(el, "isContentEditable", { value: true });
    expect(raisesKeyboard(el)).toBe(expected);
  });
});

describe("markIosStandalone", () => {
  it.each([true, false])("marks <html> only in an installed iOS app: %s", (standalone) => {
    const unmark = markIosStandalone(document, standalone);
    expect(document.documentElement.hasAttribute("data-ios-standalone")).toBe(standalone);
    unmark();
    expect(document.documentElement.hasAttribute("data-ios-standalone")).toBe(false);
  });
});
