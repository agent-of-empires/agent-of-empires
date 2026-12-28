// @vitest-environment jsdom

import { afterEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { shownIn, unitScale } from "../../../lib/numberUnits";
import type { NumberUnit, ZeroMeaning } from "../../../lib/types";
import { PlainRow } from "../SettingRow";
import { UnitNumberField } from "../UnitNumberField";

afterEach(cleanup);

const ROW = { labelId: "l", controlId: "c", describedBy: "d" };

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

  it("starts the box's description with its unit, which follows a pick", () => {
    const unitOf = (box: HTMLElement) =>
      document.getElementById(box.getAttribute("aria-describedby")!.split(" ")[0]!)?.textContent;
    render(<UnitNumberField label="Wait" value={43200} onChange={vi.fn()} row={ROW} unit="minutes" />);
    const box = screen.getByRole("spinbutton");
    expect(unitOf(box)).toBe("days");
    fireEvent.change(screen.getByLabelText("Wait unit"), { target: { value: "1" } });
    expect(unitOf(box)).toBe("min");
    cleanup();
    render(<UnitNumberField label="Tasks" value={5} onChange={vi.fn()} row={ROW} unit="tasks" />);
    expect(unitOf(screen.getByRole("spinbutton"))).toBe("tasks");
  });

  it("shows a large whole count exactly", () => {
    render(<UnitNumberField label="Tasks" value={4194304} onChange={vi.fn()} row={ROW} unit="tasks" />);
    expect((screen.getByRole("spinbutton") as HTMLInputElement).value).toBe("4194304");
  });
});

describe("one edit for the number, its unit and its 0", () => {
  const field = (value: number, onChange = vi.fn(), max?: number) => {
    const view = render(
      <UnitNumberField
        label="Wait"
        value={value}
        onChange={onChange}
        row={ROW}
        unit="minutes"
        max={max}
        zero="forever"
        fill={43200}
      />,
    );
    return {
      onChange,
      view,
      box: screen.getByRole("spinbutton"),
      picker: screen.getByLabelText("Wait unit"),
      toggle: screen.getByRole("switch"),
    };
  };

  it.each<[string, number, (f: ReturnType<typeof field>) => void, number]>([
    // 1 h: type 24, open the picker, pick min, leave
    [
      "type, pick, leave",
      60,
      ({ box, picker }) => {
        fireEvent.change(box, { target: { value: "24" } });
        fireEvent.focusOut(box, { relatedTarget: picker });
        fireEvent.change(picker, { target: { value: "1" } });
        fireEvent.focusOut(picker, { relatedTarget: null });
      },
      24,
    ],
    // 30 days: pick min, type 45, press Enter
    [
      "pick, type, Enter",
      43200,
      ({ box, picker }) => {
        fireEvent.change(picker, { target: { value: "1" } });
        fireEvent.focusOut(picker, { relatedTarget: box });
        fireEvent.change(box, { target: { value: "45" } });
        fireEvent.keyDown(box, { key: "Enter" });
      },
      45,
    ],
    // 30 days: pick min, leave. An untouched number converts, so the policy is unchanged.
    [
      "pick only, leave",
      43200,
      ({ box, picker }) => {
        fireEvent.change(picker, { target: { value: "1" } });
        expect((box as HTMLInputElement).value).toBe("43200");
        fireEvent.focusOut(picker, { relatedTarget: null });
      },
      null,
    ],
    // 30 days: type 5, click Keep forever. The typed amount never reaches the Daemon.
    [
      "type, then Keep forever",
      43200,
      ({ box, toggle }) => {
        fireEvent.change(box, { target: { value: "5" } });
        fireEvent.focusOut(box, { relatedTarget: toggle });
        fireEvent.click(toggle);
      },
      0,
    ],
    // 1 h: type 4.1. Float error makes it 245.99999999999997 min; the Daemon takes whole numbers.
    [
      "type a decimal, leave",
      60,
      ({ box }) => {
        fireEvent.change(box, { target: { value: "4.1" } });
        fireEvent.focusOut(box, { relatedTarget: null });
      },
      246,
    ],
    // 30 days: type 0.001, 1.44 min. A real fraction is refused, like an amount out of range.
    [
      "type a fraction of the stored unit, leave",
      43200,
      ({ box }) => {
        fireEvent.change(box, { target: { value: "0.001" } });
        fireEvent.focusOut(box, { relatedTarget: null });
      },
      null,
    ],
    // 30 days, pick min: 0.0000001 min must not become 0, which is Keep forever.
    [
      "type a positive fraction near zero in the stored unit, leave",
      43200,
      ({ box, picker }) => {
        fireEvent.change(picker, { target: { value: "1" } });
        fireEvent.change(box, { target: { value: "0.0000001" } });
        fireEvent.focusOut(box, { relatedTarget: null });
      },
      null,
    ],
    // 30 days: 3650.000001 days is 5256000.00144 min, a real fraction that only float error may round away.
    [
      "type a large amount whose product is a fraction, leave",
      43200,
      ({ box }) => {
        fireEvent.change(box, { target: { value: "3650.000001" } });
        fireEvent.focusOut(box, { relatedTarget: null });
      },
      null,
    ],
  ])("%s saves once, when the edit is done", (_, value, steps, saved) => {
    const f = field(value);
    steps(f);
    expect(f.onChange.mock.calls).toEqual(saved === null ? [] : [[saved]]);
  });

  it("leaving Keep forever opens the box on the fill and saves it only when the edit is done", () => {
    const onChange = vi.fn();
    render(
      <UnitNumberField
        label="Wait"
        value={0}
        onChange={onChange}
        row={ROW}
        unit="minutes"
        zero="forever"
        fill={43200}
      />,
    );
    const toggle = screen.getByRole("switch");
    fireEvent.click(toggle);
    const box = screen.getByRole("spinbutton");
    expect([(box as HTMLInputElement).value, document.activeElement === box, onChange.mock.calls]).toEqual([
      "30",
      true,
      [],
    ]);
    fireEvent.click(toggle); // back to Keep forever: nothing was saved, nothing is
    fireEvent.click(toggle);
    fireEvent.focusOut(screen.getByRole("spinbutton"), { relatedTarget: null });
    expect(onChange.mock.calls).toEqual([[43200]]);
  });

  it("drops a draft when the saved value becomes 0", () => {
    const f = field(60);
    fireEvent.change(f.box, { target: { value: "2" } });
    const at = (value: number) =>
      f.view.rerender(
        <UnitNumberField label="Wait" value={value} onChange={f.onChange} row={ROW} unit="minutes" zero="forever" />,
      );
    at(0);
    at(180);
    expect((screen.getByRole("spinbutton") as HTMLInputElement).value).toBe("3");
  });

  it("drops an untouched pick when the saved value changes under it", () => {
    const f = field(120);
    fireEvent.change(f.picker, { target: { value: "1" } });
    f.view.rerender(<UnitNumberField label="Wait" value={90} onChange={f.onChange} row={ROW} unit="minutes" />);
    expect((f.box as HTMLInputElement).value).toBe("90");
    fireEvent.focusOut(f.picker, { relatedTarget: null });
    expect(f.onChange).not.toHaveBeenCalled();
  });

  it("says a fraction of the stored unit won't save", () => {
    const f = field(43200);
    fireEvent.change(f.box, { target: { value: "0.001" } });
    expect([f.box.getAttribute("aria-invalid"), !!screen.queryByText("Must be a whole number of min")]).toEqual([
      "true",
      true,
    ]);
  });

  it("keeps a typed number and its unit when the saved value changes under it", () => {
    const f = field(120);
    fireEvent.change(f.box, { target: { value: "3" } });
    f.view.rerender(<UnitNumberField label="Wait" value={90} onChange={f.onChange} row={ROW} unit="minutes" />);
    fireEvent.focusOut(f.box, { relatedTarget: null });
    expect(f.onChange.mock.calls).toEqual([[180]]);
  });

  it("saves no typed amount outside the range, says why, and goes back to the saved value", () => {
    const f = field(10, vi.fn(), 600);
    fireEvent.change(f.box, { target: { value: "1" } });
    fireEvent.change(f.picker, { target: { value: "1440" } });
    fireEvent.keyDown(f.box, { key: "Enter" });
    expect([f.box.getAttribute("aria-invalid"), screen.getByText("At most 10 h").id]).toEqual([
      "true",
      f.box.getAttribute("aria-describedby")?.split(" ").pop(),
    ]);
    fireEvent.focusOut(f.picker, { relatedTarget: null });
    expect(f.onChange).not.toHaveBeenCalled();
    expect((f.box as HTMLInputElement).value).toBe("10");
  });
});

describe("what a 0 means", () => {
  it.each<[ZeroMeaning, number, boolean, number]>([
    ["off", 0, false, 3600], // off: the switch turns the setting on, filling in the fill
    ["off", 60, true, 0],
    ["unlimited", 0, true, 3600], // a named 0: the switch is on at 0, and leaving it fills in
    ["default", 4096, false, 0],
  ])("%s at %d: switch %s, a click and leaving save %d", (zero, value, on, saved) => {
    const onChange = vi.fn();
    render(
      <UnitNumberField label="L" value={value} onChange={onChange} row={ROW} unit="tasks" zero={zero} fill={3600} />,
    );
    expect(screen.queryAllByRole("spinbutton")).toHaveLength(value === 0 ? 0 : 1);
    const toggle = screen.getByRole("switch");
    expect(toggle.getAttribute("aria-checked")).toBe(String(on));
    fireEvent.click(toggle);
    fireEvent.focusOut(toggle, { relatedTarget: null });
    expect(onChange.mock.calls).toEqual([[saved]]);
  });

  it("names a named switch by its setting, and never gives it the row's control id", () => {
    const { rerender } = render(
      <UnitNumberField label="Purge" value={30} onChange={vi.fn()} row={ROW} unit="minutes" zero="forever" />,
    );
    const toggle = screen.getByRole("switch");
    const [label, words] = toggle.getAttribute("aria-labelledby")!.split(" ");
    expect([label, document.getElementById(words!)?.textContent, toggle.getAttribute("aria-describedby")]).toEqual([
      "l",
      "Keep forever",
      "d",
    ]);
    rerender(<UnitNumberField label="Purge" value={0} onChange={vi.fn()} row={ROW} unit="minutes" zero="forever" />);
    expect(screen.getByRole("switch").id).not.toBe("c");
  });

  it.each(["Purge after", "Trashed Sessions are purged"])("leaves Keep forever on after a click on %s", (text) => {
    const onChange = vi.fn();
    render(
      <PlainRow label="Purge after" summary="Trashed Sessions are purged after this long." placement="unit">
        {(row) => (
          <UnitNumberField
            label="Purge after"
            value={0}
            onChange={onChange}
            row={row}
            unit="minutes"
            zero="forever"
            fill={43200}
          />
        )}
      </PlainRow>,
    );
    fireEvent.click(screen.getByText(text, { exact: false }));
    fireEvent.focusOut(document.activeElement ?? document.body, { relatedTarget: null });
    expect(screen.getByRole("switch").getAttribute("aria-checked")).toBe("true");
    expect(screen.queryByRole("spinbutton")).toBeNull();
    expect(onChange).not.toHaveBeenCalled();
  });

  it("moves focus to the switch when Enter saves 0", () => {
    const onChange = vi.fn();
    const { rerender } = render(
      <UnitNumberField label="Purge" value={30} onChange={onChange} row={ROW} unit="minutes" zero="forever" />,
    );
    const box = screen.getByRole("spinbutton");
    box.focus();
    fireEvent.change(box, { target: { value: "0" } });
    fireEvent.keyDown(box, { key: "Enter" });
    rerender(<UnitNumberField label="Purge" value={0} onChange={onChange} row={ROW} unit="minutes" zero="forever" />);
    expect(onChange.mock.calls).toEqual([[0]]);
    expect(document.activeElement).toBe(screen.getByRole("switch"));
  });
});
