import { useEffect, useRef, useState, type RefObject } from "react";
import { fetchAgents, restartSession } from "../../lib/api";
import type { AgentInfo } from "../../lib/types";
import { CHOICE, CHOICE_SELECTED } from "../../lib/surfaces";
import { reportError, reportInfo } from "../../lib/toastBus";
import { CancelButton, ConfirmButton, Dialog } from "../Dialog";
import { useFocusTrap } from "../../hooks/useFocusTrap";
import { useCloseOnBuild, useConfirmKeys, useDialogFocus } from "../dialogHooks";

// The Daemon persists the tool swap before launch hooks, so a failed restart may still have switched.
const MAY_HAVE_APPLIED = "The switch may already have applied.";

// Daemon refusals that changed nothing, so the switch cannot have applied.
const NOTHING_CHANGED = new Set([
  "host_only_agent_in_sandbox",
  "lifecycle_locked",
  "session_archived",
  "session_trashed",
]);

/** Restarts a terminal session on another installed tool; it stays open on a refusal. */
export function SwitchToolDialog({
  sessionId,
  sessionTitle,
  currentTool,
  isSandboxed,
  hasWorktree,
  profile,
  onClose,
  building = false,
  returnFocusTo,
}: {
  sessionId: string;
  sessionTitle: string;
  currentTool: string;
  isSandboxed: boolean;
  hasWorktree: boolean;
  profile: string;
  onClose: () => void;
  /** The Session is building its sandbox image. */
  building?: boolean;
  /** Restores focus here on close; the menu item that opened the dialog is already gone. */
  returnFocusTo?: RefObject<HTMLElement | null>;
}) {
  // Null while loading or when the list could not be read.
  const [agents, setAgents] = useState<AgentInfo[] | null>(null);
  const [loaded, setLoaded] = useState(false);
  const [picked, setPicked] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [mayHaveApplied, setMayHaveApplied] = useState(true);
  // The Daemon may have swapped the tool before a failure, so the original is no longer known to be current.
  const [currentUnknown, setCurrentUnknown] = useState(false);
  // A ref, not state, so an Enter+click double fire sends one request.
  const sendingRef = useRef(false);
  const mountedRef = useRef(true);
  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  useEffect(() => {
    let live = true;
    void fetchAgents(profile).then((list) => {
      if (!live) return;
      setAgents(list?.filter((a) => a.installed && !((isSandboxed || hasWorktree) && a.host_only)) ?? null);
      setLoaded(true);
    });
    return () => {
      live = false;
    };
  }, [profile, isSandboxed, hasWorktree]);

  useCloseOnBuild(busy, building, onClose);

  const confirm = async () => {
    if (!picked || sendingRef.current) return;
    sendingRef.current = true;
    setBusy(true);
    setError(null);
    const result = await restartSession(sessionId, { tool: picked });
    sendingRef.current = false;
    const message = (result.message ?? "please try again").replace(/[.\s]+$/, "");
    const applied = !(result.code && NOTHING_CHANGED.has(result.code));
    if (result.ok) reportInfo(`Restarting ${sessionTitle} on ${picked}…`);
    // Closed before the Daemon answered: a toast keeps a refusal visible.
    else if (!mountedRef.current)
      reportError(`Couldn't switch ${sessionTitle} to ${picked}: ${message}.${applied ? ` ${MAY_HAVE_APPLIED}` : ""}`);
    if (!mountedRef.current) return;
    setBusy(false);
    if (result.ok) onClose();
    else {
      if (applied) setCurrentUnknown(true);
      setMayHaveApplied(applied);
      setError(message);
    }
  };
  // Confirm starts disabled, so focus lands on Cancel.
  const cancelRef = useRef<HTMLButtonElement | null>(null);
  useDialogFocus(cancelRef, false, returnFocusTo);
  // useDialogFocus hands focus back on close.
  const dialogRef = useRef<HTMLDivElement | null>(null);
  useFocusTrap(() => dialogRef.current);
  useConfirmKeys(onClose, () => void confirm(), busy);

  return (
    <Dialog
      id="switch-tool-dialog"
      title="Switch agent"
      rootRef={dialogRef}
      onDismiss={onClose}
      footer={
        <>
          <CancelButton buttonRef={cancelRef} onClick={onClose} />
          <ConfirmButton onClick={() => void confirm()} busy={busy} disabled={!picked} testId="switch-tool-confirm">
            {busy ? "Switching…" : "Switch agent"}
          </ConfirmButton>
        </>
      }
    >
      <p className="text-[13px] md:text-body text-text-secondary">
        <span className="font-mono text-text-primary">{sessionTitle}</span> restarts on the tool you pick. It resumes
        that agent&apos;s earlier conversation when the agent supports it and AoE saved its context, and starts fresh
        otherwise. Switching to another account of the same agent carries this conversation over when it can. AoE keeps
        the current agent&apos;s saved conversation when it can, so switching back resumes it if that agent supports it.
      </p>
      {isSandboxed && (
        <p data-testid="switch-tool-container-warning" className="mt-2 text-[13px] md:text-body text-text-secondary">
          Switching discards this Session&apos;s container. Files outside the Working directory and the Sandbox&apos;s
          mounted folders are lost, including anything installed inside the container.
        </p>
      )}
      {!loaded && <p className="mt-3 text-[13px] md:text-body text-text-secondary">Loading agents…</p>}
      {loaded && !agents && (
        <p role="alert" className="mt-3 text-[13px] md:text-body text-text-primary">
          Couldn&apos;t list the installed agents. Please try again.
        </p>
      )}
      {agents && (
        <div role="radiogroup" aria-label="Agent" className="mt-3 flex flex-col gap-1">
          {agents.map((a) => {
            const current = !currentUnknown && a.name === currentTool;
            return (
              <label
                key={a.name}
                className={`${picked === a.name ? CHOICE_SELECTED : CHOICE} flex items-center gap-2 ${
                  current ? "cursor-not-allowed opacity-60" : "cursor-pointer"
                }`}
              >
                <input
                  type="radio"
                  name="switch-tool"
                  value={a.name}
                  data-testid={`switch-tool-option-${a.name}`}
                  checked={picked === a.name}
                  disabled={current || busy}
                  onChange={() => setPicked(a.name)}
                />
                <span>{a.display_name}</span>
                {a.lifecycle?.state === "deprecated" && (
                  <span className="text-status-warning-text" data-testid={`switch-tool-deprecated-${a.name}`}>
                    (deprecated)
                  </span>
                )}
                {current && <span className="text-text-secondary">(current)</span>}
              </label>
            );
          })}
        </div>
      )}
      {error && (
        <p role="alert" className="mt-3 text-[13px] md:text-body text-text-primary">
          Couldn&apos;t switch the agent: {error}.{mayHaveApplied && ` ${MAY_HAVE_APPLIED}`}
        </p>
      )}
    </Dialog>
  );
}
