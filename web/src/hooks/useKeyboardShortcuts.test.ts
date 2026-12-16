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

function mount(ready = true) {
  const actions = {
    onNew: vi.fn(),
    onFocusSidebar: vi.fn(),
    onJumpToAttention: vi.fn(),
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
    ...renderHook(({ ready }) => useKeyboardShortcuts(() => actions, ready), { initialProps: { ready } }),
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

  it.each<[string, KeyboardEventInit, ActionName | null, ActionName | null]>([
    [
      "Ctrl+Alt+B toggles the right panel, not the sidebar",
      { key: "b", code: "KeyB", ctrlKey: true, altKey: true },
      "onToggleRightPanel",
      "onToggleSidebar",
    ],
    [
      "Cmd/Ctrl+Shift+N creates a scratch session",
      { key: "N", code: "KeyN", ctrlKey: true, shiftKey: true },
      "onNewScratch",
      "onNew",
    ],
  ])("%s", (_label, init, fired, notFired) => {
    const { actions } = mount();
    dispatch(document.body, init);
    if (fired) expect(actions[fired]).toHaveBeenCalledTimes(1);
    if (notFired) expect(actions[notFired]).not.toHaveBeenCalled();
  });

  it("still fires under a child that stops propagation, and detaches on unmount", () => {
    const { actions, unmount } = mount();
    const child = document.createElement("textarea");
    document.body.appendChild(child);
    child.addEventListener("keydown", (e) => e.stopPropagation());

    dispatch(child, { key: "k", ctrlKey: true });
    expect(actions.onPalette).toHaveBeenCalledTimes(1);

    unmount();
    dispatch(child, { key: "k", ctrlKey: true });
    expect(actions.onPalette).toHaveBeenCalledTimes(1);
    child.remove();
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
    expect(actions.onJumpToAttention).not.toHaveBeenCalled();
    unmount();
    container.remove();
  });

  it("handles document-dispatched global shortcuts", () => {
    const { actions, unmount } = mount();
    dispatch(document, { key: "?", code: "Slash", shiftKey: true });
    expect(actions.onHelp).toHaveBeenCalledOnce();
    unmount();
  });

  it("treats the mobile proxy as a session input only while session-owned", () => {
    const { actions, unmount } = mount();
    const proxy = document.createElement("textarea");
    proxy.dataset.keyboardProxy = "";
    document.body.appendChild(proxy);

    const unowned = dispatch(proxy, { key: "q", code: "KeyQ", ctrlKey: true });
    proxy.dataset.sessionInput = "";
    const owned = dispatch(proxy, { key: "q", code: "KeyQ", ctrlKey: true });
    delete proxy.dataset.sessionInput;
    const leftSession = dispatch(proxy, { key: "q", code: "KeyQ", ctrlKey: true });

    expect(unowned.defaultPrevented).toBe(false);
    expect(owned.defaultPrevented).toBe(true);
    expect(leftSession.defaultPrevented).toBe(false);
    expect(actions.onFocusSidebar).toHaveBeenCalledOnce();
    unmount();
    proxy.remove();
  });

  it("leaves Ctrl+Q in a regular input and Cmd+Q in a session input to the browser", () => {
    const { actions, unmount } = mount();
    const regularInput = document.createElement("input");
    document.body.appendChild(regularInput);
    const regularEvent = dispatch(regularInput, { key: "q", code: "KeyQ", ctrlKey: true });

    const terminal = document.createElement("div");
    terminal.dataset.term = "agent";
    const terminalInput = document.createElement("textarea");
    terminal.appendChild(terminalInput);
    document.body.appendChild(terminal);
    const commandEvent = dispatch(terminalInput, { key: "q", code: "KeyQ", metaKey: true });

    expect(regularEvent.defaultPrevented).toBe(false);
    expect(commandEvent.defaultPrevented).toBe(false);
    expect(actions.onFocusSidebar).not.toHaveBeenCalled();
    unmount();
    regularInput.remove();
    terminal.remove();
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

  it("marks the document ready once the listener is attached", () => {
    delete document.documentElement.dataset.shortcutsReady;
    const { unmount } = mount();
    expect(document.documentElement.dataset.shortcutsReady).toBe("true");
    unmount();
  });

  it("waits to mark the document ready until the actions can act", () => {
    delete document.documentElement.dataset.shortcutsReady;
    const { rerender, unmount } = mount(false);
    expect(document.documentElement.dataset.shortcutsReady).toBeUndefined();
    rerender({ ready: true });
    expect(document.documentElement.dataset.shortcutsReady).toBe("true");
    unmount();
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
});
