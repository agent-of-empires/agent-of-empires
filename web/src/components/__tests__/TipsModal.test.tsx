// @vitest-environment jsdom

import { afterEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render } from "@testing-library/react";

import { TipsModal } from "../TipsModal";
import type { TipDto } from "../../lib/api";

afterEach(() => {
  cleanup();
});

const TIPS: TipDto[] = [
  { id: "a", title: "First tip", body: "First body.", seen: false },
  { id: "b", title: "Second tip", body: "Second body.", seen: false },
];

function renderModal({ startIndex, onMarkSeen }: { startIndex: number; onMarkSeen: () => void }) {
  return render(
    <TipsModal
      tips={TIPS}
      startIndex={startIndex}
      enabled
      onMarkSeen={onMarkSeen}
      onSetEnabled={() => {}}
      onClose={() => {}}
    />,
  );
}

describe("TipsModal (tip of the day)", () => {
  it("opens on the start index and navigates with wraparound, marking shown tips seen", () => {
    const onMarkSeen = vi.fn();
    const { getByRole, getByText } = renderModal({ startIndex: 1, onMarkSeen });
    expect(getByText("Second tip")).toBeTruthy();
    expect(getByText("Second body.")).toBeTruthy();
    expect(getByText("Tip 2 of 2")).toBeTruthy();

    fireEvent.click(getByRole("button", { name: "Next" }));
    expect(getByText("First tip")).toBeTruthy();
    expect(getByText("Tip 1 of 2")).toBeTruthy();
    expect(onMarkSeen).toHaveBeenLastCalledWith("a");

    fireEvent.click(getByRole("button", { name: "Next" }));
    expect(getByText("Second tip")).toBeTruthy();
    expect(onMarkSeen).toHaveBeenLastCalledWith("b");

    fireEvent.click(getByRole("button", { name: "Previous" }));
    expect(getByText("Tip 1 of 2")).toBeTruthy();
  });
});
