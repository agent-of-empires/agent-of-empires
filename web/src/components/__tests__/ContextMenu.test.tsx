// @vitest-environment jsdom
import { cleanup, fireEvent, render, renderHook } from "@testing-library/react";
import { createRef } from "react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { useKeyboardShortcuts, type ShortcutActions } from "../../hooks/useKeyboardShortcuts";
import { ContextMenu } from "../ContextMenu";
import { PaneDndController } from "../PaneDndController";
import { dragEnded, dragStarted, newDragClickGuard } from "../sidebar/dnd";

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

  it("leaves Escape to a sidebar drag while a pane controller unmounts, until that drag ends", () => {
    const panes = render(
      <PaneDndController
        groupsByDock={{ right: [], bottom: [] }}
        descriptorFor={() => ({ title: "x" }) as never}
        onPlaceTab={vi.fn()}
      >
        <div />
      </PaneDndController>,
    );
    const onClose = vi.fn();
    render(
      <ContextMenu menu={{ x: 0, y: 0 }} menuRef={createRef<HTMLDivElement>()} onClose={onClose}>
        <button type="button">Rename</button>
      </ContextMenu>,
    );
    const drag = newDragClickGuard();
    dragStarted(drag);
    panes.unmount();
    fireEvent.keyDown(document.body, { key: "Escape" });
    expect(onClose).not.toHaveBeenCalled();
    dragEnded(drag);
    fireEvent.keyDown(document.body, { key: "Escape" });
    expect(onClose).toHaveBeenCalledTimes(1);
  });
});
