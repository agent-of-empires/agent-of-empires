// @vitest-environment jsdom

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";

import { fetchGroups } from "../../lib/api";
import { SessionGroupModal } from "../SessionGroupModal";

vi.mock("../../lib/api", () => ({ fetchGroups: vi.fn() }));

function setup(currentGroup = "work", onSave: (group: string) => Promise<boolean> = vi.fn().mockResolvedValue(true)) {
  const onClose = vi.fn();
  const utils = render(
    <SessionGroupModal sessionTitle="alpha" currentGroup={currentGroup} onSave={onSave} onClose={onClose} />,
  );
  return {
    ...utils,
    onSave,
    onClose,
    input: screen.getByTestId("session-group-modal-input") as HTMLInputElement,
    saveBtn: screen.getByTestId("session-group-modal-save") as HTMLButtonElement,
    cancelBtn: screen.getByRole("button", { name: "Cancel" }) as HTMLButtonElement,
  };
}

const errorText = () => screen.queryByTestId("session-group-modal-error")?.textContent;

// Braced: a function returned from beforeEach runs as its teardown.
beforeEach(() => {
  vi.mocked(fetchGroups).mockResolvedValue([]);
});
afterEach(cleanup);

describe("SessionGroupModal", () => {
  it.each([
    ["Save click", "", "  work/api  ", "work/api", "click"],
    ["Enter", "old", "new", "new", "enter"],
    ["blank value ungroups", "work", "   ", "", "click"],
    ["unchanged value closes without saving", "work", "  work  ", null, "click"],
  ] as const)("%s: saves the trimmed value then closes", async (_name, current, typed, saved, via) => {
    const { input, saveBtn, onSave, onClose } = setup(current);
    fireEvent.change(input, { target: { value: typed } });
    if (via === "enter") {
      // The open list takes the first Enter; the second saves.
      fireEvent.keyDown(input, { key: "Enter" });
      expect(onSave).not.toHaveBeenCalled();
      fireEvent.keyDown(input, { key: "Enter" });
    } else fireEvent.click(saveBtn);
    if (saved == null) expect(onSave).not.toHaveBeenCalled();
    else {
      expect(onSave).toHaveBeenCalledTimes(1);
      expect(onSave).toHaveBeenCalledWith(saved);
    }
    await waitFor(() => expect(onClose).toHaveBeenCalledTimes(1));
  });

  it.each([
    ["", "work", "Failed to update group."],
    ["work", "", "Failed to clear group."],
  ])("from %j to %j a failed save shows %j and stays open", async (current, typed, message) => {
    const { input, saveBtn, onClose } = setup(current, vi.fn().mockResolvedValue(false));
    fireEvent.change(input, { target: { value: typed } });
    input.blur();
    fireEvent.click(saveBtn);
    await waitFor(() => expect(errorText()).toBe(message));
    expect(onClose).not.toHaveBeenCalled();
    expect(saveBtn.disabled).toBe(false);
    expect(document.activeElement).toBe(input);
    expect(screen.queryByTestId("group-combobox-popup")).toBeNull();
    // Only the programmatic refocus is suppressed; a later focus opens the list.
    fireEvent.blur(input);
    fireEvent.focus(input);
    screen.getByTestId("group-combobox-popup");
    fireEvent.change(input, { target: { value: "again" } });
    expect(errorText()).toBeUndefined();
  });

  it("closes without saving via Cancel, Escape, and the backdrop but not the panel", () => {
    const { cancelBtn, input, onClose, onSave } = setup();
    fireEvent.click(cancelBtn);
    // The first Escape closes the open list, the second the dialog.
    fireEvent.keyDown(input, { key: "Escape" });
    fireEvent.keyDown(input, { key: "Escape" });
    const backdrop = screen.getByTestId("session-group-modal");
    fireEvent.click(backdrop.firstElementChild!);
    expect(onClose).toHaveBeenCalledTimes(2);
    fireEvent.click(backdrop);
    expect(onClose).toHaveBeenCalledTimes(3);
    expect(onSave).not.toHaveBeenCalled();
  });
});
