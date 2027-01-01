import type { SandboxCleanup } from "./types";

const MANUAL =
  "Sandbox cleanup needs manual recovery. Ask an administrator to check the original runtime and container on the Daemon host before starting the Session.";
const PENDING = "Sandbox cleanup is pending.";

export function sandboxCleanupGuidance(cleanup: SandboxCleanup, retryUnavailable: boolean): string {
  if (cleanup.status === "manual") return MANUAL;
  return `${PENDING} ${
    retryUnavailable ? "Ask the Session owner to finish it." : "Choose Retry sandbox cleanup in the session actions."
  }`;
}

export function sandboxCleanupFailure(code: string | undefined): string | undefined {
  if (code === "sandbox_cleanup_pending") return `${PENDING} Check the session actions for recovery.`;
  if (code === "sandbox_cleanup_recovery_required") return MANUAL;
  return undefined;
}
