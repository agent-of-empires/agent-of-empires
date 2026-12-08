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
