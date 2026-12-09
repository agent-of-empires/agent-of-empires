import { useEffect, useRef, useState, type RefObject } from "react";
import type { McpAccessChoice } from "../lib/types";
import { INPUT, FIELD_HINT } from "../lib/surfaces";
import { MCP_ACCESS_HINT, MCP_ACCESS_OPTIONS } from "../lib/mcpAccess";
import { useFocusTrap } from "../hooks/useFocusTrap";
import { CancelButton, ConfirmButton, Dialog } from "./Dialog";
import { useDialogFocus } from "./dialogHooks";
import { SessionLink } from "./SessionLink";

const DIALOG_ID = "session-mcp-access-modal";
const PROMPT_ID = `${DIALOG_ID}-prompt`;

interface Props {
  sessionTitle: string;
  current: McpAccessChoice;
  /** Sessions linked to this one; the link is dropped from either side. */
  links?: string[];
  onSave: (level: McpAccessChoice) => Promise<boolean>;
  onRemoveLink?: (peer: string) => Promise<boolean>;
  onClose: () => void;
  returnFocusTo?: RefObject<HTMLElement | null>;
}

export function SessionMcpAccessModal({
  sessionTitle,
  current,
  links = [],
  onSave,
  onRemoveLink,
  onClose,
  returnFocusTo,
}: Props) {
  const [value, setValue] = useState<McpAccessChoice>(current);
  const [unlinking, setUnlinking] = useState<string | null>(null);
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const dialogRef = useRef<HTMLDivElement | null>(null);
  const fieldRef = useRef<HTMLSelectElement | null>(null);
  useDialogFocus(fieldRef, false, returnFocusTo);
  const mounted = useRef(true);
  useEffect(() => {
    mounted.current = true;
    return () => {
      mounted.current = false;
    };
  }, []);
  useFocusTrap(() => dialogRef.current);
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key !== "Escape" || saving) return;
      const root = dialogRef.current;
      const holder = document.activeElement;
      const loose = !holder || holder === document.body;
      const owns = root?.contains(holder) || (loose && document.querySelectorAll('[aria-modal="true"]').length === 1);
      if (!owns) return;
      e.preventDefault();
      onClose();
    };
    document.addEventListener("keydown", onKey);
    return () => document.removeEventListener("keydown", onKey);
  }, [saving, onClose]);

  const unlink = async (peer: string) => {
    setUnlinking(peer);
    setError(null);
    const removed = await onRemoveLink?.(peer);
    if (!mounted.current) return;
    setUnlinking(null);
    if (removed) fieldRef.current?.focus();
    else setError("Failed to remove the link.");
  };

  const save = async () => {
    if (value === current) return onClose();
    setSaving(true);
    setError(null);
    const saved = await onSave(value);
    if (!mounted.current) return;
    if (saved) return onClose();
    setSaving(false);
    setError("Failed to update the reach of its aoe tools.");
  };

  return (
    <Dialog
      id={DIALOG_ID}
      title="Edit aoe tools reach"
      describedBy={PROMPT_ID}
      rootRef={dialogRef}
      bodyClassName="px-5 py-4 space-y-3"
      onDismiss={() => !saving && onClose()}
      footer={
        <>
          <CancelButton onClick={onClose} disabled={saving} />
          <ConfirmButton onClick={() => void save()} busy={saving} testId={`${DIALOG_ID}-save`}>
            {saving ? "Saving..." : "Save"}
          </ConfirmButton>
        </>
      }
    >
      <p id={PROMPT_ID} className="text-[13px] md:text-body text-text-secondary">
        How far the aoe tools of <span className="text-text-primary">{sessionTitle}</span> reach.
      </p>
      <label htmlFor={`${DIALOG_ID}-field`} className="sr-only">
        aoe tools reach
      </label>
      <select
        ref={fieldRef}
        id={`${DIALOG_ID}-field`}
        data-testid={`${DIALOG_ID}-field`}
        value={value}
        disabled={saving}
        onChange={(e) => {
          setValue(e.target.value as McpAccessChoice);
          setError(null);
        }}
        className={INPUT}
      >
        {MCP_ACCESS_OPTIONS.map((o) => (
          <option key={o.value} value={o.value}>
            {o.label}
          </option>
        ))}
      </select>
      <p className={FIELD_HINT}>{MCP_ACCESS_HINT}</p>
      {links.length > 0 && (
        <div data-testid={`${DIALOG_ID}-links`} className="space-y-1">
          <p className="text-meta text-text-secondary">Linked sessions: reached at own tree without a shared parent.</p>
          <ul className="space-y-1">
            {links.map((peer) => (
              <li key={peer} className="flex items-center justify-between gap-2 text-meta text-text-secondary">
                <SessionLink sessionId={peer} />
                <button
                  type="button"
                  disabled={saving || unlinking === peer}
                  onClick={() => void unlink(peer)}
                  data-testid={`${DIALOG_ID}-unlink-${peer}`}
                  className="cursor-pointer text-status-error hover:underline disabled:opacity-50"
                >
                  Remove link
                </button>
              </li>
            ))}
          </ul>
        </div>
      )}
      {error && (
        <p role="alert" data-testid={`${DIALOG_ID}-error`} className="text-[13px] md:text-body text-status-error">
          {error}
        </p>
      )}
    </Dialog>
  );
}
