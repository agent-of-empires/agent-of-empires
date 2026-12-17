import { useId, type ReactNode } from "react";
import { Check, Copy, Lock } from "lucide-react";

import type { SettingsFieldDescriptor } from "../../lib/types";
import { settingKey, settingTags } from "../../lib/settingRow";
import { SETTING_TAG } from "../../lib/surfaces";
import { COMPACT_COPY_BUTTON_CLASS, useCopy } from "../acp/useCopy";
import type { RowLabel } from "./rowLabel";

/** Where the control sits: right of the text, or under it for wide editors. Phones put `inline` under it too. */
export type ControlPlacement = "toggle" | "inline" | "block";

const CONTROL_CLASS: Record<ControlPlacement, string> = {
  toggle: "col-start-2 row-start-1 pt-0.5 md:self-center md:pt-0",
  inline: "col-span-2 pt-1.5 sm:col-span-1 sm:col-start-2 sm:row-start-1 sm:w-60 sm:pt-0 md:self-center",
  block: "col-span-2 pt-2",
};

// A phone shows the key on its own last line. With a mouse it sits after the label on the label's line and shows
// on hover or focus; it keeps its room while hidden, so rows don't jump, and opacity keeps the copy button reachable
// by Tab.
const KEY_PLACE =
  "order-2 basis-full sm:pointer-fine:order-none sm:pointer-fine:basis-0 sm:pointer-fine:flex-1 sm:pointer-fine:min-w-24 sm:pointer-fine:opacity-0 sm:pointer-fine:group-hover:opacity-100 sm:pointer-fine:group-focus-within:opacity-100";

/** A schema setting: label, tags and lock, its plain line, its copyable key, and the control. */
export function SettingRow({
  descriptor: d,
  placement,
  group = false,
  note,
  restartAbove,
  children,
}: {
  descriptor: SettingsFieldDescriptor;
  placement: ControlPlacement;
  /** A composite control with no one element to focus: the row names it as a group instead of labelling it. */
  group?: boolean;
  /** A line under the summary that describes the control too, such as a preview of its value. */
  note?: ReactNode;
  /** The id of the "Needs restart" tag on the section or page heading above; a row that needs a restart is
   *  described by it instead of showing its own. */
  restartAbove?: string;
  children: (row: RowLabel) => ReactNode;
}) {
  const id = useId();
  const tags = settingTags(d, !!restartAbove);
  const locked = d.web_write.policy === "requires_elevation";
  const metaId = `${id}-meta`;
  const summaryId = `${id}-summary`;
  const noteId = `${id}-note`;
  const describedBy = [
    tags.length > 0 || locked ? metaId : null,
    d.restart && restartAbove ? restartAbove : null,
    d.summary ? summaryId : null,
    note ? noteId : null,
  ]
    .filter(Boolean)
    .join(" ");
  const row: RowLabel = {
    labelId: `${id}-label`,
    controlId: `${id}-control`,
    describedBy: describedBy || undefined,
  };
  const key = settingKey(d);
  const Text = group ? "div" : "label";
  const [copied, copy] = useCopy();

  return (
    // With a mouse the hover tint runs to the card's edges.
    <div className="group grid grid-cols-[minmax(0,1fr)_auto] gap-x-4 py-3 sm:pointer-fine:-mx-4 sm:pointer-fine:px-4 sm:pointer-fine:hover:bg-surface-700/30">
      <div className="col-start-1 row-start-1 flex min-w-0 flex-wrap items-center gap-x-2.5 gap-y-0.5">
        {/* `contents` lets the key sit between the label's line and its summary while the summary stays inside the
            label, so clicking it still reaches the control. */}
        <Text {...(group ? {} : { htmlFor: row.controlId })} className="contents">
          <span className="flex min-w-0 max-w-full flex-wrap items-center gap-x-1.5 gap-y-1">
            <span id={row.labelId} className="text-[15px] md:text-sm text-text-primary">
              {d.label}
            </span>
            <span id={metaId} className="contents">
              {tags.map((tag) => (
                <span key={tag} className={SETTING_TAG}>
                  {tag}
                </span>
              ))}
              {locked && (
                <Lock role="img" aria-label="Asks for the passphrase" className="h-[13px] w-[13px] text-text-dim" />
              )}
            </span>
          </span>
          {d.summary && (
            <span
              id={summaryId}
              className="order-1 basis-full text-[13px] md:text-body leading-normal text-text-secondary"
            >
              {d.summary}
            </span>
          )}
          {note && (
            <span
              id={noteId}
              className="order-1 mt-0.5 basis-full text-[13px] md:text-body leading-normal text-text-secondary"
            >
              {note}
            </span>
          )}
        </Text>
        <div
          className={`flex min-w-0 items-center gap-1.5 font-mono text-[11.5px] md:text-meta text-text-dim ${KEY_PLACE}`}
        >
          <span className="truncate">{key}</span>
          <button
            type="button"
            aria-label="Copy config key"
            onClick={() => void copy(key)}
            className={COMPACT_COPY_BUTTON_CLASS}
          >
            {copied ? <Check className="h-3 w-3" aria-hidden /> : <Copy className="h-3 w-3" aria-hidden />}
          </button>
          <span aria-live="polite" className="sr-only">
            {copied ? "Copied" : ""}
          </span>
        </div>
      </div>
      <div className={CONTROL_CLASS[placement]}>{children(row)}</div>
    </div>
  );
}
