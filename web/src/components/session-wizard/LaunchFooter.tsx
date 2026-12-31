import { useLayoutEffect, type ReactNode } from "react";
import { useServerDown, OFFLINE_TITLE } from "../../lib/connectionState";
import { hasFinePointer } from "../../lib/platform";
import { launchEligible } from "./createRequest";
import { BUTTON_PRIMARY } from "../../lib/surfaces";
import { Spinner } from "../Dialog";

const ERROR_BANNER = "mb-3 rounded-lg bg-status-error/10 p-3 text-[15px] md:text-sm text-status-error";

interface LaunchData {
  path: string;
  tool: string;
  scratch: boolean;
  [key: string]: unknown;
}

interface Props {
  data: LaunchData;
  isSubmitting: boolean;
  error: string | null;
  /** Shown in place of `error`: a create the server refused. */
  failure?: ReactNode;
  onSubmit: () => void;
  /** Set while no project is chosen: Launch and its shortcut open the picker instead of sending. */
  onChooseProject?: () => void;
  /** CityHall name-only mode: the server derives the project. */
  nameOnly?: boolean;
  /** False until the wizard's profile defaults have been applied (or their
   *  fetch has failed); a launch before then would submit placeholder
   *  sandbox/worktree/yolo values. Omitted means ready. */
  defaultsReady?: boolean;
  /** Blocks Launch without showing a create, while a check that may itself resend runs. */
  held?: boolean;
}

const isMac = typeof navigator !== "undefined" && /Mac|iPhone|iPad/.test(navigator.userAgent);
/** Launch button, submit gate, Cmd/Ctrl+Enter shortcut, and error banners. */
export function LaunchFooter({
  data,
  isSubmitting,
  error,
  failure,
  onSubmit,
  onChooseProject,
  nameOnly = false,
  defaultsReady = true,
  held = false,
}: Props) {
  const offline = useServerDown();
  const canSubmit =
    !isSubmitting && !held && (!!onChooseProject || launchEligible(data, { ready: defaultsReady, offline, nameOnly }));
  const submit = onChooseProject ?? onSubmit;

  // The keyboard gate must match the button before the browser can deliver input.
  useLayoutEffect(() => {
    const handler = (e: KeyboardEvent) => {
      if (e.key === "Enter" && (e.metaKey || e.ctrlKey) && canSubmit) {
        e.preventDefault();
        if (!e.repeat) submit();
      }
    };
    window.addEventListener("keydown", handler);
    return () => window.removeEventListener("keydown", handler);
  }, [canSubmit, submit]);

  return (
    <div>
      {failure}
      {/* Shown with a failure, the error says why its actions are disabled. */}
      {error && <div className={ERROR_BANNER}>{error}</div>}
      {offline && <div className={ERROR_BANNER}>{OFFLINE_TITLE}</div>}
      <button type="button" onClick={submit} disabled={!canSubmit} className={`${BUTTON_PRIMARY} w-full`}>
        {isSubmitting ? (
          <>
            <Spinner />
            Creating session...
          </>
        ) : (
          <span>
            Launch session {hasFinePointer() && <span className="font-normal">({isMac ? "⌘" : "Ctrl"}+Enter)</span>}
          </span>
        )}
      </button>
    </div>
  );
}
