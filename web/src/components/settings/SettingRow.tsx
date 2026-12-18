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

// A phone shows the key on its own last line. With a mouse it takes the space left after the label and its tags,
// laid over that space so it never adds a line, cut to fit, and shows on hover or focus; opacity keeps the copy
// button reachable by Tab. Where less is left than the button and its gap (1.875rem: min-w-6 and gap-1.5), it reaches
// back over the line's end to fit them; clicks there still reach the label, except on the button itself.
const KEY_SLOT =
  "order-2 basis-full sm:pointer-fine:order-none sm:pointer-fine:ml-1 sm:pointer-fine:relative sm:pointer-fine:basis-0 sm:pointer-fine:flex-1 sm:pointer-fine:self-stretch sm:pointer-fine:min-w-0";
const KEY_OVER =
  "sm:pointer-fine:absolute sm:pointer-fine:inset-y-0 sm:pointer-fine:right-0 sm:pointer-fine:w-full sm:pointer-fine:min-w-[1.875rem] sm:pointer-fine:pointer-events-none sm:pointer-fine:overflow-x-clip sm:pointer-fine:opacity-0 sm:pointer-fine:group-hover:opacity-100 sm:pointer-fine:group-focus-within:opacity-100";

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
  /** The id of the "Needs restart" tag on the section heading above; a row that needs a restart is described by
   *  it instead of showing its own, and one that doesn't says "Applies now". */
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
      <div className="col-start-1 row-start-1 flex min-w-0 flex-wrap items-center gap-x-1.5 gap-y-1">
        {/* `contents` puts the label, its tags and the key on shared lines, the key after the last tag, while the
            summary stays inside the label, so clicking it still reaches the control. */}
        <Text {...(group ? {} : { htmlFor: row.controlId })} className="contents">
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
        <div className={KEY_SLOT}>
          <div
            className={`flex min-w-0 items-center gap-1.5 font-mono text-[11.5px] md:text-meta text-text-dim ${KEY_OVER}`}
          >
            <span className="pointer-events-auto truncate" title={key}>
              {key}
            </span>
            <button
              type="button"
              aria-label="Copy config key"
              onClick={() => void copy(key)}
              className={`pointer-events-auto ${COMPACT_COPY_BUTTON_CLASS}`}
            >
              {copied ? <Check className="h-3 w-3" aria-hidden /> : <Copy className="h-3 w-3" aria-hidden />}
            </button>
            <span aria-live="polite" className="sr-only">
              {copied ? "Copied" : ""}
            </span>
          </div>
        </div>
      </div>
      <div className={CONTROL_CLASS[placement]}>{children(row)}</div>
    </div>
  );
}
