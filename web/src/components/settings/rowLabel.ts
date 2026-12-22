import type { SettingsSelectOption } from "../../lib/types";

/** Set when a `SettingRow` draws the label: the control then renders only its input, named by the row. */
export interface RowLabel {
  labelId: string;
  controlId: string;
  /** Ids of the tags, lock and summary the row shows; the control is described by them. */
  describedBy?: string;
}

/** The input's id and accessible name when a row labels it. */
export function rowInputProps(row: RowLabel | undefined) {
  return row ? { id: row.controlId, "aria-labelledby": row.labelId, "aria-describedby": row.describedBy } : {};
}

/** A composite control the row labels as a group: no single element for the label to point at. */
export function rowGroupProps(row: RowLabel) {
  return { role: "group", "aria-labelledby": row.labelId, "aria-describedby": row.describedBy };
}

/** Where the control sits: right of the text, or under it for wide editors. Phones put `inline` under it too;
 *  a `number` is narrow enough to stay right of it; a `unit` number, with a picker or a zero switch, is not. A `split` control places its own parts with `CONTROL_CLASS`. */
export type ControlPlacement = "toggle" | "number" | "unit" | "inline" | "block" | "split";

export const CONTROL_CLASS: Record<ControlPlacement, string> = {
  toggle: "col-start-2 row-start-1 pt-0.5 md:self-center md:pt-0",
  number: "col-start-2 row-start-1 md:self-center",
  unit: "col-span-2 pt-1.5 sm:col-span-1 sm:col-start-2 sm:row-start-1 sm:pt-0 md:self-center",
  inline: "col-span-2 pt-1.5 sm:col-span-1 sm:col-start-2 sm:row-start-1 sm:w-60 sm:pt-0 md:self-center",
  block: "col-span-2 pt-2",
  split: "contents",
};

/** Three or fewer options that each need words show as radio rows; any other choice is a dropdown. */
export const choiceAsRadios = (options: readonly SettingsSelectOption[]) =>
  options.length <= 3 && options.every((o) => !!o.description);
