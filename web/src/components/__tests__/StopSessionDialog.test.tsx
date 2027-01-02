// @vitest-environment jsdom

import { afterEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen } from "@testing-library/react";

import { StopSessionDialog } from "../StopSessionDialog";

function setup(onConfirm: () => Promise<void> = vi.fn().mockResolvedValue(undefined)) {
  const onCancel = vi.fn();
  const utils = render(<StopSessionDialog sessionTitle="my-session" onConfirm={onConfirm} onCancel={onCancel} />);
  return { ...utils, onConfirm, onCancel, stop: screen.getByRole("button", { name: "Stop" }) };
}

afterEach(cleanup);

describe("StopSessionDialog", () => {
  it("focuses Stop, confirms on Enter only once while in flight, and cancels on Escape", () => {
    let resolve = () => {};
    const onConfirm = vi.fn(() => new Promise<void>((r) => (resolve = r)));
    const { stop, onCancel } = setup(onConfirm);
    expect(document.activeElement).toBe(stop);
    fireEvent.keyDown(document, { key: "Enter" });
    fireEvent.keyDown(document, { key: "Enter" });
    expect(onConfirm).toHaveBeenCalledTimes(1);
    fireEvent.keyDown(document, { key: "Escape" });
    expect(onCancel).toHaveBeenCalledTimes(1);
    resolve();
  });

  it("keeps Tab and Shift+Tab inside the dialog", () => {
    const { stop } = setup();
    fireEvent.keyDown(stop, { key: "Tab" });
    const cancel = screen.getByRole("button", { name: "Cancel" });
    expect(document.activeElement).toBe(cancel);
    fireEvent.keyDown(cancel, { key: "Tab", shiftKey: true });
    expect(document.activeElement).toBe(stop);
  });

  it("keeps the Enter that closed it from what is behind until it is released", () => {
    const { unmount } = setup();
    const behind = vi.fn();
    document.addEventListener("keydown", behind);
    fireEvent.keyUp(window, { key: "Enter" });
    const added = vi.spyOn(window, "addEventListener");
    unmount();
    setup().unmount();
    expect(added.mock.calls.filter(([type]) => type === "keydown" || type === "keyup")).toHaveLength(2);
    added.mockRestore();
    expect(fireEvent.keyDown(document.body, { key: "Enter", repeat: true })).toBe(false);
    expect(behind).not.toHaveBeenCalled();
    fireEvent.keyUp(document.body, { key: "Enter" });
    fireEvent.keyDown(document.body, { key: "Enter", repeat: true });
    expect(behind).toHaveBeenCalledTimes(1);
    document.removeEventListener("keydown", behind);
  });
});
