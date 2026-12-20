// @vitest-environment jsdom

import { describe, expect, it, vi } from "vitest";
import { renderHook } from "@testing-library/react";
import { IS_MAC } from "../lib/shortcuts";
import { useKeyboardShortcuts, type ShortcutActions } from "./useKeyboardShortcuts";

function dispatch(target: EventTarget, init: KeyboardEventInit) {
  const event = new KeyboardEvent("keydown", { bubbles: true, cancelable: true, ...init });
  target.dispatchEvent(event);
  return event;
}

function mount() {
  const actions = {
    onNew: vi.fn(),
    onFocusSidebar: vi.fn(),
    onNewScratch: vi.fn(),
    onDiff: vi.fn(),
    onEscape: vi.fn(),
    onHelp: vi.fn(),
    onSettings: vi.fn(),
    onPalette: vi.fn(),
    onToggleSidebar: vi.fn(),
    onToggleRightPanel: vi.fn(),
    onToggleTerminalFocus: vi.fn(),
    onSwitchTerminal: vi.fn(),
  } satisfies ShortcutActions;
  return {
    actions,
    ...renderHook(() => useKeyboardShortcuts(() => actions, true)),
  };
}

type ActionName = keyof ShortcutActions;

describe("useKeyboardShortcuts", () => {
  it.each<[string, string | null, string | null, number]>([
    ["an open field that owns Escape keeps it for its list", "", "true", 0],
    ["the same field closed lets Escape close the surface", "", "false", 1],
    ["any other open combobox, such as the palette's, doesn't", null, "true", 1],
    ["a popover that exists only while open keeps it", "open", null, 0],
  ])("%s", (_label, owns, expanded, calls) => {
    const { actions, unmount } = mount();
    const field = document.createElement("input");
    if (owns !== null) field.setAttribute("data-owns-escape", owns);
    if (expanded !== null) {
      field.setAttribute("role", "combobox");
      field.setAttribute("aria-expanded", expanded);
    }
    document.body.append(field);
    dispatch(field, { key: "Escape" });
    expect(actions.onEscape).toHaveBeenCalledTimes(calls);
    field.remove();
    unmount();
  });

  it.each<[string, KeyboardEventInit, ActionName | null]>([
    ["a bare letter does nothing", { key: "n" }, null],
    ["Escape still closes it", { key: "Escape" }, "onEscape"],
    ["a modifier shortcut still works", { key: "k", metaKey: true, ctrlKey: true }, "onPalette"],
  ])("inside a form that blocks bare shortcuts, %s", (_label, init, expected) => {
    const { actions, unmount } = mount();
    const form = document.createElement("div");
    form.setAttribute("data-no-bare-shortcuts", "true");
    const button = document.createElement("button");
    form.append(button);
    document.body.append(form);
    dispatch(button, init);
    for (const [name, fn] of Object.entries(actions)) expect(fn, name).toHaveBeenCalledTimes(name === expected ? 1 : 0);
    form.remove();
    unmount();
  });

  it.each([
    { selector: '[data-term="agent"]', label: "agent terminal" },
    { selector: '[data-term="paired"]', label: "paired terminal" },
    { selector: "[data-session-composer]", label: "structured composer" },
  ])("returns focus to the sidebar from the $label", ({ selector }) => {
    const { actions, unmount } = mount();
    const container = document.createElement("div");
    if (selector === '[data-term="agent"]') container.dataset.term = "agent";
    else if (selector === '[data-term="paired"]') container.dataset.term = "paired";
    else container.dataset.sessionComposer = "";
    const input = document.createElement("textarea");
    container.appendChild(input);
    document.body.appendChild(container);

    const event = dispatch(input, { key: "q", code: "KeyQ", ctrlKey: true });

    expect(event.defaultPrevented).toBe(true);
    expect(actions.onFocusSidebar).toHaveBeenCalledOnce();
    unmount();
    container.remove();
  });

  it("keeps bare shortcuts textless", () => {
    const { actions, unmount } = mount();
    dispatch(document.body, { key: "n" });
    expect(actions.onNew).toHaveBeenCalledOnce();

    const input = document.createElement("input");
    document.body.appendChild(input);
    dispatch(input, { key: "n" });
    expect(actions.onNew).toHaveBeenCalledOnce();

    const select = document.createElement("select");
    document.body.appendChild(select);
    dispatch(select, { key: "s" });
    expect(actions.onSettings).not.toHaveBeenCalled();
    unmount();
    input.remove();
    select.remove();
  });

  it("runs a page chord and skips a bare key while the page is typing", () => {
    const { actions, unmount } = mount();
    const mod = IS_MAC ? { metaKey: true, ctrlKey: false } : { metaKey: false, ctrlKey: true };
    window.dispatchEvent(
      new CustomEvent("aoe-page-key", {
        detail: { key: "k", code: "KeyK", altKey: false, shiftKey: false, repeat: false, typing: true, ...mod },
      }),
    );
    window.dispatchEvent(
      new CustomEvent("aoe-page-key", {
        detail: {
          key: "n",
          code: "KeyN",
          metaKey: false,
          ctrlKey: false,
          altKey: false,
          shiftKey: false,
          repeat: false,
          typing: true,
        },
      }),
    );
    expect(actions.onPalette).toHaveBeenCalledOnce();
    expect(actions.onNew).not.toHaveBeenCalled();
    unmount();
  });

  it("runs a shortcut once while its key is held, here and from a plugin page", () => {
    const { actions, unmount } = mount();
    const mod = IS_MAC ? { metaKey: true } : { ctrlKey: true };
    const held: [KeyboardEventInit, ActionName][] = [
      [{ key: "b", code: "KeyB", ...mod }, "onToggleSidebar"],
      [{ key: "s", code: "KeyS" }, "onSettings"],
    ];
    for (const [init, action] of held) {
      dispatch(document.body, init);
      // Still cancelled, so the browser does not act on the repeat either.
      expect(dispatch(document.body, { ...init, repeat: true }).defaultPrevented).toBe(true);
      expect(actions[action]).toHaveBeenCalledOnce();
      for (const repeat of [false, true])
        window.dispatchEvent(
          new CustomEvent("aoe-page-key", {
            detail: { metaKey: false, ctrlKey: false, altKey: false, shiftKey: false, typing: false, ...init, repeat },
          }),
        );
      expect(actions[action]).toHaveBeenCalledTimes(2);
    }
    unmount();
  });
});
