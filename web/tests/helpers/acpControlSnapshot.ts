import type {
  AcpConnectionUnavailability,
  AcpState,
  ConfigOptionSwitchFailure,
  ReducedState,
} from "../../src/lib/acpTypes";

/** A fixture's declared current receipt, deliberately independent of replay/SIDs/socket-open. */
export function currentControlSnapshot(
  state: AcpState,
  receipt: {
    ready: boolean;
    unavailable?: AcpConnectionUnavailability | null;
    wakeEligible?: boolean;
    rateLimitPark?: ReducedState["rate_limit_park"];
    recovery?: ReducedState["recovery"];
  },
  seq = state.lastSeq,
): { kind: "reduced_state"; seq: number; state: ReducedState; unchanged: string[] } {
  const unavailable = receipt.unavailable ?? null;
  const refused = state.configOptionSwitchFailed;
  const reported = (failure: ConfigOptionSwitchFailure) => ({
    config_id: failure.configId,
    value: failure.value,
    reason: failure.reason,
    seq: failure.seq,
  });
  return {
    kind: "reduced_state",
    seq,
    unchanged: [],
    state: {
      agent: state.agent ?? "claude",
      model: state.model,
      mode: state.mode,
      current_plan: state.plan,
      in_flight_tool: unavailable ? null : state.inFlightTool,
      pending_approvals: unavailable ? [] : state.pendingApprovals,
      pending_elicitations: unavailable ? [] : state.pendingElicitations,
      thinking: !unavailable && state.thinking ? { started_at: "2026-01-01T00:00:00Z" } : null,
      rate_limit: state.rateLimit,
      rate_limit_park: receipt.rateLimitPark ?? null,
      available_commands: state.availableCommands,
      available_modes: state.availableModes,
      current_mode_id: state.currentModeId,
      config_option_switch_failed: refused
        ? { ...reported(refused), earlier: refused.earlier?.map(reported) }
        : undefined,
      auth_status: state.authStatus,
      turn_active: !unavailable && state.serverTurnActive,
      cancelling: !unavailable && state.cancelling,
      compacting: !unavailable && state.compacting,
      session_notices: state.sessionNotices,
      prompt_failed: state.promptFailed,
      background_tasks: state.backgroundTasks.map((task) => ({
        task_id: task.taskId,
        command: task.command,
        status: task.status,
        exit_code: task.exitCode,
        started_at: task.startedAt,
        ended_at: task.endedAt,
        workflow: task.workflow,
      })),
      workflow_runs: Object.entries(state.workflowRuns).map(([toolCallId, run]) => ({
        task_id: run.taskId,
        tool_call_id: toolCallId,
        name: run.name,
        summary: run.summary,
        finished: run.finished ?? false,
        ended_at: run.endedAt ?? null,
      })),
      operation_error: state.lastErrorEvidence,
      recovery: receipt.recovery,
      integration_lost: state.integrationLost ?? null,
      connection_unavailable: unavailable,
      connection_ready: receipt.ready && unavailable === null,
      prompt_wake_eligible: receipt.wakeEligible === true && unavailable === null,
      last_seq: state.lastSeq,
    },
  };
}
