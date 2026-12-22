// @vitest-environment jsdom

import { afterEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { shownIn, unitScale } from "../../../lib/numberUnits";
import type { NumberUnit, ZeroMeaning } from "../../../lib/types";
import { UnitNumberField } from "../UnitNumberField";

afterEach(cleanup);

const ROW = { labelId: "l", controlId: "c" };

describe("number units", () => {
  it.each<[NumberUnit, number, number, number]>([
    ["seconds", 3600, 1, 3600], // the largest unit that divides it
    ["seconds", 90, 90, 1], // no larger unit divides it, so it stays in seconds
    ["minutes", 2880, 2, 1440],
    ["mib", 2048, 2, 1024],
    ["seconds", 0, 0, 1],
  ])("%s %d shows as %d of %d", (unit, stored, value, factor) => {
    expect(shownIn(stored, unitScale(unit)!)).toEqual({ value, factor });
  });

  it("never offers a unit smaller than the stored one", () => {
    expect(unitScale("minutes")!.map(([w]) => w)).not.toContain("sec");
  });

  it("saves in the stored unit, from the box and from the picker", () => {
    const onChange = vi.fn();
    render(<UnitNumberField label="Purge after" value={60} onChange={onChange} row={ROW} unit="minutes" />);
    const box = screen.getByRole("spinbutton");
    fireEvent.change(box, { target: { value: "3" } });
    fireEvent.blur(box);
    expect(onChange).toHaveBeenLastCalledWith(180);
    fireEvent.change(screen.getByLabelText("Purge after unit"), { target: { value: "1440" } });
    expect(onChange).toHaveBeenLastCalledWith(1440);
  });
});

describe("what a 0 means", () => {
  it.each<[ZeroMeaning, number, boolean, number]>([
    ["off", 0, false, 3600], // off: the switch turns the setting on, filling in the fill
    ["off", 60, true, 0],
    ["unlimited", 0, true, 3600], // a named 0: the switch is on at 0, and leaving it fills in
    ["default", 4096, false, 0],
  ])("%s at %d: switch %s, a click saves %d", (zero, value, on, saved) => {
    const onChange = vi.fn();
    render(
      <UnitNumberField label="L" value={value} onChange={onChange} row={ROW} unit="tasks" zero={zero} fill={3600} />,
    );
    expect(screen.queryAllByRole("spinbutton")).toHaveLength(value === 0 ? 0 : 1);
    const toggle = screen.getByRole("switch");
    expect(toggle.getAttribute("aria-checked")).toBe(String(on));
    fireEvent.click(toggle);
    expect(onChange).toHaveBeenCalledWith(saved);
  });
});
