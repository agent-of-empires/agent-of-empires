import { useEffect, useId, useRef, useState } from "react";
import { isImeComposing } from "../../lib/ime";
import { groupDisplayName } from "../../lib/sidebarGroups";

interface Props {
  path: string;
  /** Resolves to the refusal to show, or null once renamed. */
  onRename: (path: string) => Promise<string | null>;
  /** Given the new path as its write starts. */
  onSaving: (to: string) => void;
  /** Given the new path after a rename. */
  onClose: (renamedTo?: string) => void;
  /** Focus moved on from an unchanged name: hide the field, leaving focus where it went. */
  onLeave: () => void;
}

/** A Group's name edited in place, its parent fixed: Enter saves, Escape or leaving it unchanged cancels, and a
 *  refusal keeps it open with the reason. */
export function GroupRenameField({ path, onRename, onSaving, onClose, onLeave }: Props) {
  const at = path.lastIndexOf("/");
  const parent = path.slice(0, Math.max(at, 0));
  const leaf = path.slice(at + 1);
  const [value, setValue] = useState(leaf);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const input = useRef<HTMLInputElement>(null);
  const errorId = useId();
  useEffect(() => input.current?.select(), []);

  const save = async () => {
    const name = value.trim();
    if (!name || name === leaf) return onClose();
    // The parent stays; a slash would move the Group instead.
    if (name.includes("/")) return setError("A group name can't contain /. Its parent stays as it is.");
    const to = parent ? `${parent}/${name}` : name;
    setBusy(true);
    onSaving(to);
    const refusal = await onRename(to);
    setBusy(false);
    if (refusal === null) onClose(to);
    else setError(refusal);
  };

  // The row is a drag handle; keys and presses here are the field's.
  return (
    <div
      className="flex-1 min-w-0"
      onPointerDown={(e) => e.stopPropagation()}
      // The browser's own menu, for Paste or Select, not the header's.
      onContextMenu={(e) => e.stopPropagation()}
    >
      <div className="flex items-center gap-1 min-w-0">
        {parent && (
          <span className="min-w-0 truncate md:text-body max-md:text-[15px] text-text-dim">
            {groupDisplayName(parent)} /
          </span>
        )}
        <input
          ref={input}
          autoFocus
          value={value}
          readOnly={busy}
          aria-label="Group name"
          data-owns-escape="open"
          aria-invalid={error !== null}
          aria-describedby={error ? errorId : undefined}
          data-testid="sidebar-group-rename-input"
          onChange={(e) => {
            setValue(e.target.value);
            setError(null);
          }}
          onKeyDown={(e) => {
            e.stopPropagation();
            // Enter and Escape that confirm or cancel a composition are the input method's.
            if (isImeComposing(e)) return;
            if (e.key === "Enter") {
              e.preventDefault();
              if (!busy) void save();
            } else if (e.key === "Escape") {
              e.preventDefault();
              // Closing mid-write wouldn't stop the write, and its refusal would have nowhere to show.
              if (!busy) onClose();
            }
          }}
          onBlur={() => !busy && value.trim() === leaf && onLeave()}
          className="min-w-24 flex-1 rounded-md border border-surface-700/70 bg-surface-900 px-1.5 py-0.5 text-[16px] md:text-body text-text-primary focus:border-brand-600 focus:outline-none"
        />
      </div>
      {error && (
        <p id={errorId} role="alert" className="mt-1 text-meta text-status-error-text">
          {error}
        </p>
      )}
    </div>
  );
}
