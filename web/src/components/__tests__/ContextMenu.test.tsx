// @vitest-environment jsdom
import { cleanup, fireEvent, render, renderHook } from "@testing-library/react";
import { createRef } from "react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { useKeyboardShortcuts, type ShortcutActions } from "../../hooks/useKeyboardShortcuts";
import { ContextMenu } from "../ContextMenu";

afterEach(() => {
  cleanup();
  document.body.innerHTML = "";
});

describe("ContextMenu on a desktop", () => {
  it("closes on Escape from outside without running an app shortcut or moving focus", () => {
    const action = vi.fn();
    const actions = new Proxy({} as ShortcutActions, { get: () => action });
    const getActions = () => actions;
    renderHook(() => useKeyboardShortcuts(getActions));
    fireEvent.keyDown(document.body, { key: "Escape" });
    expect(action).toHaveBeenCalledTimes(1);
    action.mockClear();

    const opener = document.body.appendChild(document.createElement("button"));
    const elsewhere = document.body.appendChild(document.createElement("button"));
    const onClose = vi.fn(() => opener.focus());
    render(
      <ContextMenu menu={{ x: 0, y: 0 }} menuRef={createRef<HTMLDivElement>()} onClose={onClose}>
        <button type="button">Rename</button>
      </ContextMenu>,
    );
    elsewhere.focus();
    fireEvent.keyDown(elsewhere, { key: "Escape" });
    expect(onClose).toHaveBeenCalledTimes(1);
    expect(action).not.toHaveBeenCalled();
    expect(document.activeElement).toBe(elsewhere);
  });
});
