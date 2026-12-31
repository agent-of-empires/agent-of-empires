// @vitest-environment jsdom

import { describe, expect, it, vi } from "vitest";
import { fireEvent, render, screen } from "@testing-library/react";

import { EmptyTrashConfirm } from "../EmptyTrashConfirm";

describe("EmptyTrashConfirm (#3167)", () => {
  it("fires onConfirm once under a synchronous double confirm (firedRef guard)", () => {
    // Rendered standalone with an inert onConfirm that does not unmount, so the confirm button stays mounted and a
    // second synchronous click re-enters confirm(); firedRef swallows it.
    const onConfirm = vi.fn();
    render(<EmptyTrashConfirm sessionCount={2} onConfirm={onConfirm} onCancel={vi.fn()} />);

    const button = screen.getByTestId("empty-trash-confirm");
    fireEvent.click(button);
    fireEvent.click(button);

    expect(onConfirm).toHaveBeenCalledTimes(1);
  });
});
