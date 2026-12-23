import { useContext, useId, type ReactNode } from "react";
import { Check, Copy, Lock } from "lucide-react";

import type { SettingsFieldDescriptor } from "../../lib/types";
import { SettingsPageContext, settingKey, settingTags } from "../../lib/settingRow";
import { SETTING_TAG } from "../../lib/surfaces";
import { COMPACT_COPY_BUTTON_CLASS, useCopy } from "../acp/useCopy";
import { CONTROL_CLASS, type ControlPlacement, type RowLabel } from "./rowLabel";

// A phone shows the key on its own last line. With a mouse it takes the space left after the label and its tags,
// laid over that space so it never adds a line, cut to fit, and shows on hover or focus; opacity keeps the copy
// button reachable by Tab. Where less is left than the button and its gap (1.875rem: min-w-6 and gap-1.5), it reaches
// back over the line's end to fit them; clicks there still reach the label, except on the button itself.
const KEY_SLOT =
  "order-2 basis-full min-w-0 sm:pointer-fine:order-none sm:pointer-fine:ml-1 sm:pointer-fine:relative sm:pointer-fine:basis-0 sm:pointer-fine:flex-1 sm:pointer-fine:self-stretch";
const KEY_OVER =
  "sm:pointer-fine:absolute sm:pointer-fine:inset-y-0 sm:pointer-fine:right-0 sm:pointer-fine:w-full sm:pointer-fine:min-w-[1.875rem] sm:pointer-fine:pointer-events-none sm:pointer-fine:opacity-0 sm:pointer-fine:group-hover:opacity-100 sm:pointer-fine:group-focus-within:opacity-100";

/** A row's label, its plain line and the control, in the grid every Settings row shares. `meta` follows the label,
 *  `after` takes the rest of its line, and `describedBy` adds ids from outside the row. */
export function PlainRow({
  label,
  summary,
  note,
  placement,
  group = false,
  meta,
  after,
  describedBy: outside = [],
  children,
}: {
  label: ReactNode;
  summary?: ReactNode;
  /** A line under the summary that describes the control too, such as a preview of its value. */
  note?: ReactNode;
  placement: ControlPlacement;
  /** A composite control with no one element to focus: the row names it as a group instead of labelling it. */
  group?: boolean;
  meta?: ReactNode;
  after?: ReactNode;
  describedBy?: string[];
  children: (row: RowLabel) => ReactNode;
}) {
  const id = useId();
  const metaId = `${id}-meta`;
  const summaryId = `${id}-summary`;
  const noteId = `${id}-note`;
  const describedBy = [meta ? metaId : null, ...outside, summary ? summaryId : null, note ? noteId : null]
    .filter(Boolean)
    .join(" ");
  const row: RowLabel = {
    labelId: `${id}-label`,
    controlId: `${id}-control`,
    describedBy: describedBy || undefined,
  };
  const Text = group ? "div" : "label";

  return (
    // With a mouse the hover tint runs to the card's edges.
    <div className="group grid grid-cols-[minmax(0,1fr)_auto] gap-x-4 py-3 sm:pointer-fine:-mx-4 sm:pointer-fine:px-4 sm:pointer-fine:hover:bg-surface-700/30">
      <div className="col-start-1 row-start-1 flex min-w-0 flex-wrap items-center gap-x-1.5 gap-y-1">
        {/* `contents` puts the label, its tags and the key on shared lines, the key after the last tag, while the
            summary stays inside the label, so clicking it still reaches the control. */}
        <Text {...(group ? {} : { htmlFor: row.controlId })} className="contents">
          <span id={row.labelId} className="text-[15px] md:text-sm text-text-primary">
            {label}
          </span>
          {meta && (
            <span id={metaId} className="contents">
              {meta}
            </span>
          )}
          {summary && (
            <span
              id={summaryId}
              className="order-1 basis-full text-[13px] md:text-body leading-normal text-text-secondary"
            >
              {summary}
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
        {after}
      </div>
      <div className={CONTROL_CLASS[placement]}>{children(row)}</div>
    </div>
  );
}

/** A schema setting: a PlainRow with its tags and lock, and its copyable key. */
export function SettingRow({
  descriptor: d,
  placement,
  group = false,
  note,
  restartAbove,
  sharedAbove,
  heading,
  children,
}: {
  descriptor: SettingsFieldDescriptor;
  placement: ControlPlacement;
  group?: boolean;
  note?: ReactNode;
  /** The id of the "Needs restart" tag on the section heading above; a row that needs a restart is described by
   *  it instead of showing its own, and one that doesn't says "Applies now". */
  restartAbove?: string;
  /** The id of the "Same for every Profile" tag on the section heading above, which this row then leaves off. */
  sharedAbove?: string;
  /** The section's heading, so a tag it already says is left off. */
  heading?: string;
  children: (row: RowLabel) => ReactNode;
}) {
  const tags = settingTags(d, {
    ...useContext(SettingsPageContext),
    restartAbove: !!restartAbove,
    sharedAbove: !!sharedAbove,
    heading,
  });
  const locked = d.web_write.policy === "requires_elevation";
  const key = settingKey(d);
  const [copied, copy] = useCopy();
  const outside = [d.restart && restartAbove ? restartAbove : null, sharedAbove ?? null].filter(
    (x): x is string => !!x,
  );

  return (
    <PlainRow
      label={d.label}
      summary={d.summary || undefined}
      note={note}
      placement={placement}
      group={group}
      meta={
        tags.length > 0 || locked ? (
          <>
            {tags.map((tag) => (
              <span key={tag} className={SETTING_TAG}>
                {tag}
              </span>
            ))}
            {locked && (
              <Lock role="img" aria-label="Asks for the passphrase" className="h-[13px] w-[13px] text-text-dim" />
            )}
          </>
        ) : undefined
      }
      describedBy={outside}
      after={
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
      }
    >
      {children}
    </PlainRow>
  );
}
