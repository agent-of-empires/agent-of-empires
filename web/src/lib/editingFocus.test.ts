// @vitest-environment jsdom

import { describe, expect, it } from "vitest";
import { isShortcutInput } from "./editingFocus";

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
