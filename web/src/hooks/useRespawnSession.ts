import { useState } from "react";
import type { EstablishmentRecovery } from "../lib/acpTypes";

export type RespawnState = "idle" | "retrying" | "ok" | "failed";

/** Read a structured refusal's message and code, or retain its plain text. */
function failureDetail(body: string): { message: string; code?: string } {
  try {
    const parsed = JSON.parse(body);
    if (typeof parsed?.message === "string" && parsed.message) {
      return { message: parsed.message, code: typeof parsed.error === "string" ? parsed.error : undefined };
    }
  } catch {
    // Plain text.
  }
  return { message: body };
}

export const unconfirmedRestart = "Could not confirm the agent restarted. Check the session before trying again.";

function recoveryFailure(message: string, code?: string, conflictCode?: string): string {
  // Header codes also work when the Daemon's human-readable detail changes.
  if (conflictCode === "spawn_cancelled") return "A stop request cancelled the agent restart.";
  if (conflictCode === "restart_in_progress") return "An agent restart is already in progress. Wait for it to finish.";
  switch (code) {
    case "restart_recovery_refused":
    case "sandbox_required":
    case "worker_capacity_full":
    case "agent_not_allowed":
    case "registry_busy":
      return message;
    case undefined: {
      // These older responses carry a plain-text code, optionally followed by details.
      const separator = message.indexOf(":");
      switch (separator === -1 ? message : message.slice(0, separator)) {
        case "worker_not_stopped":
          return "The previous agent has not finished stopping. Try again shortly.";
        case "restart_in_progress":
          return "An agent restart is already in progress. Wait for it to finish.";
        case "switch_in_progress":
          return "An agent switch is already in progress. Wait for it to finish.";
        case "purge_in_progress":
          return "This session is being permanently deleted. The agent cannot restart.";
        case "spawn_cancelled":
          return "A stop request cancelled the agent restart.";
      }
      break;
    }
  }
  return unconfirmedRestart;
}

function postAcp(sessionId: string, action: "restart" | "spawn", body = "{}"): Promise<Response> {
  return fetch(`/api/sessions/${encodeURIComponent(sessionId)}/acp/${action}`, {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body,
  });
}

export async function restartAgentWorker(id: string): Promise<{ ok: boolean; message?: string }> {
  try {
    const res = await postAcp(id, "restart");
    if (res.ok) return { ok: true };
    const conflict = res.status === 409 ? (res.headers.get("AoE-Error-Code") ?? undefined) : undefined;
    if (conflict === "restart_in_progress") return { ok: true };
    const body = await res.text().catch(() => "");
    const { message } = failureDetail(body);
    const isSentence = /^[A-Z][^]*\.$/.test(body);
    const readable = conflict !== "spawn_cancelled" && (message !== body || isSentence);
    return { ok: false, message: readable ? message : recoveryFailure(body, undefined, conflict) };
  } catch {
    return { ok: false, message: unconfirmedRestart };
  }
}

interface RespawnSnapshot {
  resetKey: string | null;
  incident: number;
  state: RespawnState;
  error: string | null;
  /** The failure's full body, untruncated, for comparing with the error it retried. */
  detail: string | null;
}

export function useRespawnSession(
  sessionId: string,
  resetKey: string | null = null,
  {
    restart = false,
    onFailed,
  }: {
    /** Restart the worker. Recovery requires its own success and displays plain-language failures. */
    restart?: boolean | "recovery";
    /** Called with the status and full detail. The cancellation code is reserved for a typed conflict; other body codes remain display data. */
    onFailed?: (status: number | null, error: string, detail: string, code?: string) => void;
  } = {},
) {
  const [snapshot, setSnapshot] = useState<RespawnSnapshot>({
    resetKey,
    incident: 0,
    state: "idle",
    error: null,
    detail: null,
  });
  if (resetKey !== snapshot.resetKey) {
    setSnapshot({ resetKey, incident: snapshot.incident + 1, state: "idle", error: null, detail: null });
  }
  const isCurrent = snapshot.resetKey === resetKey;
  const state = isCurrent ? snapshot.state : "idle";
  const error = isCurrent ? snapshot.error : null;
  const detail = isCurrent ? snapshot.detail : null;

  const respawn = async (recovery?: EstablishmentRecovery): Promise<boolean> => {
    const activeResetKey = resetKey;
    const activeIncident = snapshot.incident;
    // A request can outlive its incident; don't let it write into the next one.
    const settle = (state: RespawnState, error: string | null, detail: string | null = error) =>
      setSnapshot((prev) =>
        prev.incident === activeIncident
          ? { resetKey: activeResetKey, incident: activeIncident, state, error, detail }
          : prev,
      );
    settle("retrying", null);
    try {
      const res = await postAcp(
        sessionId,
        restart ? "restart" : "spawn",
        recovery ? JSON.stringify({ recovery }) : undefined,
      );
      if (res.ok) {
        settle("ok", null);
        return true;
      }
      const headerCode = res.headers?.get("AoE-Error-Code") ?? undefined;
      const { message: body, code } = failureDetail(await res.text().catch(() => ""));
      // Only a typed conflict can join another device's restart; recovery cannot confirm its choice that way.
      if (!recovery && restart === true && res.status === 409 && headerCode === "restart_in_progress") {
        settle("ok", null);
        return true;
      }
      const error =
        restart === "recovery"
          ? recoveryFailure(body, code, res.status === 409 ? headerCode : undefined)
          : `Server returned ${res.status}. ${body.slice(0, 200)}`.trim();
      settle("failed", error, body);
      const refusal =
        res.status === 409 && headerCode === "spawn_cancelled"
          ? "spawn_cancelled"
          : code === "spawn_cancelled"
            ? undefined
            : code;
      onFailed?.(res.status, error, body || error, refusal);
      return false;
    } catch (e) {
      const detail = e instanceof Error ? e.message : String(e);
      const error = restart === "recovery" ? unconfirmedRestart : detail;
      settle("failed", error, detail);
      onFailed?.(null, error, detail);
      return false;
    }
  };

  return { state, error, detail, respawn };
}
