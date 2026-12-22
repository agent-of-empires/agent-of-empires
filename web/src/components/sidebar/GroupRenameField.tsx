import { useEffect, useId, useRef, useState } from "react";
import { groupDisplayName } from "../../lib/sidebarGroups";

interface Props {
  path: string;
  /** Resolves to the refusal to show, or null once renamed. */
  onRename: (path: string) => Promise<string | null>;
  onClose: () => void;
}

/** A Group's name edited in place, its parent fixed: Enter saves, Escape or leaving it unchanged cancels, and a
 *  refusal keeps it open with the reason. */
export function GroupRenameField({ path, onRename, onClose }: Props) {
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
    setBusy(true);
    const refusal = await onRename(parent ? `${parent}/${name}` : name);
    setBusy(false);
    if (refusal === null) onClose();
    else setError(refusal);
  };

  // The row is a drag handle; keys and presses here are the field's.
  return (
    <div className="flex-1 min-w-0" onPointerDown={(e) => e.stopPropagation()}>
      <div className="flex items-center gap-1 min-w-0">
        {parent && (
          <span className="shrink-0 md:text-body max-md:text-[15px] text-text-dim">{groupDisplayName(parent)} /</span>
        )}
        <input
          ref={input}
          autoFocus
          value={value}
          readOnly={busy}
          aria-label="Group name"
          aria-invalid={error !== null}
          aria-describedby={error ? errorId : undefined}
          data-testid="sidebar-group-rename-input"
          onChange={(e) => {
            setValue(e.target.value);
            setError(null);
          }}
          onKeyDown={(e) => {
            e.stopPropagation();
            if (e.key === "Enter") {
              e.preventDefault();
              if (!busy) void save();
            } else if (e.key === "Escape") {
              e.preventDefault();
              onClose();
            }
          }}
          onBlur={() => !busy && value.trim() === leaf && onClose()}
          className="min-w-0 flex-1 rounded-md border border-surface-700/70 bg-surface-900 px-1.5 py-0.5 text-[16px] md:text-body text-text-primary focus:border-brand-600 focus:outline-none"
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
