// @vitest-environment jsdom

import { describe, expect, it } from "vitest";
import {
  isShortcutInput,
  markIosStandalone,
  mayHaveSoftKeyboard,
  raisesKeyboard,
  setPluginPageTextFocused,
} from "./editingFocus";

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

describe("isShortcutInput", () => {
  it.each([
    ["<input>", true],
    ["<textarea></textarea>", true],
    ["<select></select>", true],
    ['<button type="button"></button>', false],
    ["<div></div>", false],
  ])("%s -> %s", (html, expected) => {
    document.body.innerHTML = html;
    expect(isShortcutInput(document.body.firstElementChild)).toBe(expected);
  });

  it("treats a contenteditable and a no-bare-shortcuts form as typing", () => {
    document.body.innerHTML =
      '<div contenteditable="true"></div><form data-no-bare-shortcuts><button>Go</button></form>';
    const editable = document.body.firstElementChild as HTMLElement;
    Object.defineProperty(editable, "isContentEditable", { value: true });
    expect(isShortcutInput(editable)).toBe(true);
    expect(isShortcutInput(document.querySelector("button"))).toBe(true);
  });
});

describe("mayHaveSoftKeyboard", () => {
  it("trusts a plugin page report and still assumes any other iframe", () => {
    document.body.innerHTML = '<iframe data-aoe-plugin-page></iframe><iframe id="other"></iframe>';
    const page = document.body.firstElementChild;
    const other = document.getElementById("other");
    setPluginPageTextFocused(null);
    expect(mayHaveSoftKeyboard(page)).toBe(true);
    setPluginPageTextFocused(false);
    expect(mayHaveSoftKeyboard(page)).toBe(false);
    expect(mayHaveSoftKeyboard(other)).toBe(true);
    setPluginPageTextFocused(true);
    expect(mayHaveSoftKeyboard(page)).toBe(true);
    setPluginPageTextFocused(null);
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
