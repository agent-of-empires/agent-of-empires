import { useId, useLayoutEffect, useRef, useState, type KeyboardEvent } from "react";
import { INPUT } from "../../lib/surfaces";
import { isImeComposing } from "../../lib/ime";
import { ZERO_LABEL, shownIn, unitScale, unitWord } from "../../lib/numberUnits";
import type { NumberUnit, ZeroMeaning } from "../../lib/types";
import { Switch } from "./FormFields";
import { rowInputProps, type RowLabel } from "./rowLabel";
import { PlainRow } from "./SettingRow";

/** An untouched amount in `factor`: exact when whole, else short enough for the box. */
const amountIn = (stored: number, factor: number) => {
  const n = stored / factor;
  return String(Number.isInteger(n) ? n : Number(n.toPrecision(6)));
};

/**
 * A number in the compact cell: the box, then its unit (a picker for time and size, else a word), then a switch
 * where 0 is not an amount. The box, the picker and the switch are one edit, saved once in the stored unit on Enter
 * or when focus leaves the control, so no step on the way reaches the Daemon. Picking a unit converts an untouched
 * amount and keeps a typed one. Leaving 0 opens the box on `fill`, saved like any other edit.
 */
export function UnitNumberField({
  label,
  value,
  onChange,
  min,
  max,
  row,
  unit,
  zero,
  fill,
}: {
  label: string;
  value: number;
  onChange: (v: number) => void;
  min?: number;
  max?: number;
  row: RowLabel;
  unit?: NumberUnit;
  zero?: ZeroMeaning;
  fill?: number;
}) {
  const scale = unit ? unitScale(unit) : null;
  const factorOf = (stored: number) => (scale ? shownIn(stored, scale).factor : 1);
  // `base` is the stored value an untouched draft stands for; typing clears it.
  type Draft = { amount: string; factor: number; base: number | null };
  const [draft, setDraft] = useState<Draft | null>(null);
  // A 0 that arrives, from the server or a failed save, ends any draft: the box it belonged to is gone.
  const [seen, setSeen] = useState(value);
  if (seen !== value) {
    setSeen(value);
    if (value === 0 && zero !== undefined && draft) setDraft(null);
    // An untouched draft (a pick, or leaving 0) would write its old base over the newer value, so it ends too.
    else if (draft && draft.base !== null) setDraft(null);
  }
  const savedFactor = factorOf(value);
  const edit: Draft = draft ?? { amount: amountIn(value, savedFactor), factor: savedFactor, base: value };
  // Stored values are whole. Only a picked unit's product snaps, and only past float error (4.1 h is
  // 245.99999999999997 min), never to 0; any real fraction of the stored unit is refused.
  const raw = edit.base ?? Number(edit.amount) * edit.factor;
  const whole = Math.round(raw);
  const stored =
    edit.factor !== 1 && whole !== 0 && Math.abs(raw - whole) <= 4 * Number.EPSILON * Math.abs(whole) ? whole : raw;
  // An amount outside the range is refused, not saved.
  const inRange = (min === undefined || stored >= min) && (max === undefined || stored <= max);
  const valid = edit.amount.trim() !== "" && Number.isInteger(stored) && inRange;
  const atZero = zero !== undefined && value === 0 && !draft;
  // Why an amount won't save, while it is typed: a fraction of the stored unit, or a picked amount out of range.
  const inUnits = (v: number) => {
    if (!scale) return unit ? `${v} ${unitWord(unit)}` : String(v);
    const at = shownIn(v, scale);
    return `${at.value} ${scale.find(([, f]) => f === at.factor)?.[0] ?? ""}`;
  };
  const problem =
    !draft || valid || edit.amount.trim() === "" || Number.isNaN(stored)
      ? null
      : !Number.isInteger(stored)
        ? `Must be a whole number${unit ? ` of ${unitWord(unit)}` : ""}`
        : min !== undefined && max !== undefined
          ? `From ${inUnits(min)} to ${inUnits(max)}`
          : min !== undefined
            ? `At least ${inUnits(min)}`
            : `At most ${inUnits(max!)}`;
  const problemId = useId();
  // The box's description starts with its unit, as the picker or the word beside it shows it.
  const unitId = useId();
  const shownUnit = scale ? scale.find(([, f]) => f === edit.factor)?.[0] : unit && unitWord(unit);

  const root = useRef<HTMLDivElement>(null);
  const box = useRef<HTMLInputElement>(null);
  // Enter on 0 removes the focused box, so the switch takes focus; leaving 0 hands it to the new box.
  const refocus = useRef<"switch" | "box" | null>(null);
  useLayoutEffect(() => {
    if (refocus.current === "switch") root.current?.querySelector<HTMLElement>("[role=switch]")?.focus();
    if (refocus.current === "box") box.current?.focus();
    refocus.current = null;
  }, [atZero]);

  const save = (enter: boolean) => {
    if (!draft) return;
    if (!valid) {
      if (!enter) setDraft(null);
      return;
    }
    if (enter && zero !== undefined && stored === 0) refocus.current = "switch";
    if (stored !== value) onChange(stored);
    setDraft(null);
  };
  const onEnter = (e: KeyboardEvent) => {
    if (e.key === "Enter" && !isImeComposing(e)) save(true);
  };
  const pick = (factor: number) =>
    setDraft(
      edit.base === null ? { ...edit, factor } : { amount: amountIn(edit.base, factor), factor, base: edit.base },
    );
  const toZero = () => {
    setDraft(null);
    if (value !== 0) onChange(0);
  };
  const leaveZero = () => {
    const start = fill ?? 1;
    refocus.current = "box";
    setDraft({ amount: amountIn(start, factorOf(start)), factor: factorOf(start), base: start });
  };

  // With `off` the switch is the setting itself; the other meanings name what their 0 does, so their switch is
  // named by the setting and those words. It never takes the row's control id: a click on the row's text must not
  // leave 0, since the fill would then save.
  const words = zero ? ZERO_LABEL[zero] : null;
  const wordsId = useId();
  const toggle = zero && (
    <label
      className="flex shrink-0 items-center gap-2 whitespace-nowrap text-[13px] md:text-body text-text-secondary"
      onMouseDown={(e) => {
        // A press could blur the box and save its amount before the click's 0: the words and the gap can't take
        // focus, nor can the button in Safari or macOS Firefox. Focusing the switch keeps focus in the control.
        const knob = e.currentTarget.querySelector<HTMLElement>("[role=switch]");
        if (!knob) return;
        e.preventDefault();
        knob.focus();
      }}
    >
      {words && <span id={wordsId}>{words}</span>}
      <Switch
        checked={words ? atZero : !atZero}
        onChange={(on) => ((words ? on : !on) ? toZero() : leaveZero())}
        name={
          words
            ? { "aria-labelledby": `${row.labelId} ${wordsId}`, "aria-describedby": row.describedBy }
            : atZero
              ? { "aria-labelledby": row.labelId, "aria-describedby": row.describedBy }
              : { "aria-labelledby": row.labelId }
        }
      />
    </label>
  );

  return (
    <div className="flex flex-col items-end gap-1">
      <div
        ref={root}
        className="flex items-center justify-end gap-2"
        onBlur={(e) => {
          if (!root.current?.contains(e.relatedTarget as Node | null)) save(false);
        }}
      >
        {!atZero && (
          <>
            {/* 88px alone; beside a unit, 72px with narrow padding fits five digits, as 30 days in minutes needs. */}
            <div className={`shrink-0 ${unit ? "w-[4.5rem]" : "w-[5.5rem]"}`}>
              <input
                ref={box}
                type="number"
                {...rowInputProps(row)}
                aria-describedby={
                  [shownUnit && unitId, row.describedBy, problem && problemId].filter(Boolean).join(" ") || undefined
                }
                value={edit.amount}
                onChange={(e) => setDraft({ amount: e.target.value, factor: edit.factor, base: null })}
                onKeyDown={onEnter}
                aria-invalid={!valid || undefined}
                // Bounds only in the stored unit, where they are whole: in a larger one the shown amount is rounded
                // and could sit past them (1 min is 0.000694444 days), so the field's own check is the only one there.
                min={edit.factor === 1 ? min : undefined}
                max={edit.factor === 1 ? max : undefined}
                step="any"
                // No spin buttons: on hover they cover the value in a 64px box; arrow keys and unit pickers step it.
                className={`${unit ? INPUT.replace("px-3", "px-2") : INPUT} aria-invalid:border-status-error aria-invalid:focus:border-status-error text-right tabular-nums [appearance:textfield] [&::-webkit-inner-spin-button]:appearance-none [&::-webkit-outer-spin-button]:appearance-none`}
              />
            </div>
            {scale ? (
              <div className="shrink-0">
                <span id={unitId} className="sr-only">
                  {shownUnit}
                </span>
                {/* As wide as its longest unit, with the right padding kept clear for the native arrow. */}
                <select
                  aria-label={`${label} unit`}
                  value={edit.factor}
                  onChange={(e) => pick(Number(e.target.value))}
                  onKeyDown={onEnter}
                  className={`${INPUT.replace("w-full", "w-auto")} pr-6`}
                >
                  {scale.map(([word, f]) => (
                    <option key={word} value={f}>
                      {word}
                    </option>
                  ))}
                </select>
              </div>
            ) : (
              unit && (
                <span id={unitId} className="shrink-0 text-[13px] md:text-body text-text-secondary">
                  {unitWord(unit)}
                </span>
              )
            )}
          </>
        )}
        {toggle}
      </div>
      {problem && (
        <p id={problemId} className="text-[12px] md:text-meta text-status-error-text">
          {problem}
        </p>
      )}
    </div>
  );
}

/** A number preference in the row every Settings setting uses; it commits on blur or Enter. */
export function NumberRow({
  label,
  description,
  value,
  onChange,
  min,
  max,
}: {
  label: string;
  description?: string;
  value: number;
  onChange: (v: number) => void;
  min?: number;
  max?: number;
}) {
  return (
    <PlainRow label={label} summary={description} placement="number">
      {(row) => <UnitNumberField label={label} value={value} onChange={onChange} min={min} max={max} row={row} />}
    </PlainRow>
  );
}
