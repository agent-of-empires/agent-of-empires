// @vitest-environment jsdom

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen } from "@testing-library/react";

import { SnoozeModal } from "../sidebar/SnoozeModal";

function setup() {
  const onPick = vi.fn();
  render(<SnoozeModal title="t" onCancel={() => {}} onPick={onPick} />);
  return { onPick };
}
const change = (id: string, value: string) => fireEvent.change(screen.getByTestId(id), { target: { value } });
const click = (id: string) => fireEvent.click(screen.getByTestId(id));

afterEach(cleanup);

describe("SnoozeModal", () => {
  it.each([
    ["3", null, 180],
    ["45", "m", 45],
    ["2", "d", 2 * 24 * 60],
    ["1", "w", 7 * 24 * 60],
    ["0", null, null],
    ["5", "w", null],
  ])("custom %s %s picks %s", (value, unit, minutes) => {
    const { onPick } = setup();
    change("snooze-modal-custom-value", value);
    if (unit) change("snooze-modal-custom-unit", unit);
    click("snooze-modal-custom-submit");
    if (minutes == null) {
      expect(onPick).not.toHaveBeenCalled();
      expect(screen.queryByTestId("snooze-modal-custom-error")).not.toBeNull();
    } else {
      expect(onPick).toHaveBeenCalledWith(minutes);
    }
  });
});

describe("with a fixed clock", () => {
  beforeEach(() => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date("2026-06-01T12:00:00Z"));
  });
  afterEach(() => vi.useRealTimers());

  it("converts a future datetime to minutes from now", () => {
    const { onPick } = setup();
    // Five days out stays within bounds under any host timezone offset.
    change("snooze-modal-until-value", "2026-06-06T12:00");
    click("snooze-modal-until-submit");
    const minutes = onPick.mock.calls[0]![0] as number;
    expect(minutes).toBeGreaterThan(4 * 24 * 60);
    expect(minutes).toBeLessThan(30 * 24 * 60);
  });
});
