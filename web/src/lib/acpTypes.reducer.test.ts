import { describe, expect, it } from "vitest";
import { reducer } from "../hooks/acpSession/reducer";

import {
  applyEvent,
  applyReducedState,
  emptyAcpState,
  isVisiblyBusy,
  nativeInputAvailable,
  canSubmitPromptIntent,
  revokeNativeAuthority,
  mergeSnapshotRows,
  mergeToolPresentation,
  openFailures,
  patchServerRow,
  MAX_FINISHED_BACKGROUND_TASKS,
  QUEUED_ATTACHMENTS_EXPIRED,
  shellTasks,
  transcriptRowToActivity,
  type AcpEvent,
  type AcpState,
  type ConfigOptionDescriptor,
  type ReducedState,
  type ToolCall,
  type SessionRecovery,
} from "./acpTypes";

const runningIds = (state: AcpState) =>
  state.backgroundTasks.filter((t) => t.status === "running").map((t) => t.taskId);

const ev = (state: AcpState, seq: number, event: AcpEvent) => applyEvent(state, { session_id: "s-1", seq, event });

function tc(id: string, over: Partial<ToolCall> = {}): ToolCall {
  return {
    id,
    name: "Bash",
    kind: "execute",
    args_preview: "{}",
    started_at: "2026-01-01T00:00:00Z",
    ...over,
  };
}

function reducedState(over: Partial<ReducedState> = {}): ReducedState {
  return {
    agent: "claude",
    model: null,
    mode: "Default",
    current_plan: null,
    in_flight_tool: null,
    pending_approvals: [],
    pending_elicitations: [],
    thinking: null,
    rate_limit: null,
    available_commands: [],
    available_modes: [],
    current_mode_id: null,
    turn_active: false,
    cancelling: false,
    compacting: false,
    ...over,
  };
}

describe("applyReducedState (Tier 1.2)", () => {
  it("adopts the server's control state verbatim", () => {
    const approval = {
      nonce: "n-1",
      tool_call: tc("t-1"),
      destructive: true,
      requested_at: "2026-01-01T00:00:00Z",
    };
    const next = applyReducedState(
      emptyAcpState(),
      reducedState({
        agent: "codex",
        model: "gpt-5",
        mode: "Plan",
        current_plan: { plan_id: "p-1", version: 1, steps: [{ id: "s-1", title: "one", status: "Pending" }] },
        in_flight_tool: tc("t-9"),
        pending_approvals: [approval],
        thinking: { started_at: "2026-01-01T00:00:00Z" },
        rate_limit: { status: "limited", resets_at: null, kind: "usage" },
        available_commands: [{ name: "review", description: "Review", accepts_input: true }],
        available_modes: [{ id: "plan", name: "Plan" }],
        current_mode_id: "plan",
        cancelling: true,
        compacting: true,
      }),
    );
    expect(next.agent).toBe("codex");
    expect(next.model).toBe("gpt-5");
    expect(next.mode).toBe("Plan");
    expect(next.plan?.steps).toHaveLength(1);
    expect(next.inFlightTool?.id).toBe("t-9");
    expect(next.pendingApprovals).toEqual([approval]);
    expect(next.thinking).toBe(true);
    expect(next.rateLimit?.status).toBe("limited");
    expect(next.availableCommands).toHaveLength(1);
    expect(next.availableModes).toHaveLength(1);
    expect(next.currentModeId).toBe("plan");
    expect(next.cancelling).toBe(true);
    expect(next.compacting).toBe(true);
  });

  it("leaves lastSeq alone so the raw-frame dedupe still governs replay", () => {
    const seeded = { ...emptyAcpState(), lastSeq: 12 };
    expect(applyReducedState(seeded, reducedState()).lastSeq).toBe(12);
  });

  it("replaces config options from old history with the daemon's, and keeps them when omitted", () => {
    const model = (current_value: string): ConfigOptionDescriptor => ({
      id: "model",
      name: "Model",
      category: "model",
      current_value,
      options: [{ value: current_value, name: current_value }],
    });
    const stale = { ...emptyAcpState(), configOptions: [model("old")] };
    const adopted = applyReducedState(stale, reducedState({ config_options: [model("new")] }));
    expect(adopted.configOptions).toEqual([model("new")]);
    expect(applyReducedState(adopted, reducedState(), ["config_options"]).configOptions).toEqual([model("new")]);
  });

  it("takes the daemon's refused options, and keeps a dismissed one dismissed", () => {
    const refused = (config_id: string, value: string) => ({ config_id, value, reason: "not offered" });
    const failed = { ...refused("effort", "high"), seq: 3, earlier: [{ ...refused("model", "new"), seq: 2 }] };
    const both = reducedState({ config_option_switch_failed: failed });
    const shown = (state: AcpState) =>
      openFailures(state.configOptionSwitchFailed)
        .filter((failure) => !failure.dismissed)
        .map((failure) => failure.configId);

    let state = applyReducedState(emptyAcpState(), both);
    expect(shown(state)).toEqual(["effort", "model"]);
    state = reducer(state, { kind: "dismiss_config_option_switch_failed" });
    // The state is rebuilt once the daemon has dropped the events after its cursor, then older events arrive.
    state = applyReducedState(reducer(state, { kind: "reset" }), both, [], 4);
    state = ev(state, 4, { ConfigOptionSwitchFailed: refused("model", "new") });
    expect(shown(state)).toEqual([]);
    // Also when the events come again before the daemon's state.
    let replayed = reducer(state, { kind: "reset" });
    // An old list can name the value that was refused after it.
    const options = [{ id: "model", name: "Model", category: "model", current_value: "new", options: [] }];
    replayed = ev(replayed, 1, { ConfigOptionsUpdated: { options } });
    replayed = ev(replayed, 2, { ConfigOptionSwitchFailed: refused("model", "new") });
    replayed = ev(replayed, 3, { ConfigOptionSwitchFailed: refused("effort", "high") });
    expect(shown(replayed)).toEqual([]);
    expect(shown(applyReducedState(replayed, both, [], 4))).toEqual([]);
    // The same refusal after another try is a new one.
    const again = reducedState({ config_option_switch_failed: { ...failed, seq: 5 } });
    expect(shown(applyReducedState(state, again, [], 5))).toEqual(["effort"]);
    for (const seq of [5, 6]) state = ev(state, seq, { ConfigOptionSwitchFailed: refused("model", "new") });
    expect(shown(state)).toEqual(["model"]);
    expect(state.configOptionSwitchFailed?.earlier?.[0]).not.toHaveProperty("earlier");
    // A snapshot from before that refusal doesn't take it back; a later one without it does.
    expect(shown(applyReducedState(state, reducedState(), [], 5))).toEqual(["model"]);
    expect(applyReducedState(state, reducedState(), [], 6).configOptionSwitchFailed).toBeNull();
  });

  it("keeps a locally-resolved card hidden until the server drops it", () => {
    const approval = {
      nonce: "n-1",
      tool_call: tc("t-1"),
      destructive: false,
      requested_at: "2026-01-01T00:00:00Z",
    };
    const pending = reducedState({ pending_approvals: [approval] });
    let state = applyReducedState(emptyAcpState(), pending);
    expect(state.pendingApprovals).toHaveLength(1);

    state = { ...state, pendingApprovals: [], locallyResolved: ["n-1"] };
    state = applyReducedState(state, pending);
    expect(state.pendingApprovals).toEqual([]);

    state = applyReducedState(state, reducedState());
    expect(state.locallyResolved).toEqual([]);
    state = applyReducedState(state, pending);
    expect(state.pendingApprovals).toHaveLength(1);
  });
});

describe("applyEvent / PromptRejected (#1196)", () => {
  const rejected = (text: string): AcpEvent => ({ PromptRejected: { reason: "another prompt in flight", text } });

  it("records a Retry pill and retires the spinner for that submission", () => {
    const state = ev(ev(emptyAcpState(), 1, { UserPromptSent: { text: "do thing" } }), 2, rejected("do thing"));
    expect(state.rejectedPrompts).toEqual([
      expect.objectContaining({ id: "rejected-2", text: "do thing", reason: "another prompt in flight" }),
    ]);
    expect(state.turnActive).toBe(false);
  });

  it("keeps an expired-attachment rejection when the following queued prompt starts", () => {
    let state = ev(emptyAcpState(), 1, rejected("old retryable prompt"));
    state = ev(state, 2, {
      PromptRejected: { reason: QUEUED_ATTACHMENTS_EXPIRED, text: "read the missing file" },
    });
    state = ev(state, 3, { UserPromptSent: { text: "continue without that prompt" } });

    expect(state.rejectedPrompts).toEqual([
      expect.objectContaining({ id: "rejected-2", text: "read the missing file" }),
    ]);
    expect(state.turnActive).toBe(true);
  });

  it("keeps the rejected prompt's stored attachments for Retry (#5662)", () => {
    const attachments = [{ id: "a 1", kind: "image" as const, mime_type: "image/png", name: "shot.png", size: 3 }];
    const state = applyEvent(emptyAcpState(), {
      session_id: "s/1",
      seq: 4,
      event: { PromptRejected: { reason: "prompt_failed", text: "", attachments } },
    });
    expect(state.rejectedPrompts[0]!.attachments).toEqual([
      {
        id: "a 1",
        kind: "image",
        mimeType: "image/png",
        name: "shot.png",
        size: 3,
        url: "/api/sessions/s%2F1/acp/attachments/a%201",
      },
    ]);
  });
});

describe("applyEvent / background agents", () => {
  const launched: AcpEvent = {
    BackgroundAgentLaunched: {
      agent_id: "a1",
      tool_call_id: "task-1",
      description: "map backend",
      prompt: "do it",
      model: "claude-opus-4-8",
      started_at: "2026-06-27T00:00:00Z",
    },
  };
  const progress = (status: string, tool_count: number, at: string, over = {}): AcpEvent => ({
    BackgroundAgentProgress: { agent_id: "a1", status, tool_count, at, ...over },
  });
  const completed: AcpEvent = {
    BackgroundAgentCompleted: { agent_id: "a1", status: "completed", result: "done", ended_at: "2026-06-27T00:00:10Z" },
  };
  const agent = (...events: AcpEvent[]) =>
    events.reduce((s, e, i) => ev(s, i + 1, e), emptyAcpState()).backgroundAgents;

  it("builds, updates, and finalizes a record", () => {
    expect(agent(launched)).toEqual([
      expect.objectContaining({ status: "running", toolCallId: "task-1", endedAt: null }),
    ]);
    const running = progress("running", 4, "2026-06-27T00:00:05Z", { last_tool: "Read", last_text: "scanning" });
    expect(agent(launched, running)[0]).toMatchObject({ toolCount: 4, lastTool: "Read" });
    expect(agent(launched, running, completed)[0]).toMatchObject({ status: "completed", result: "done" });
  });
});

describe("applyEvent / subagent roster", () => {
  const launched: AcpEvent = {
    BackgroundAgentLaunched: {
      agent_id: "a1",
      tool_call_id: "task-1",
      description: "map backend",
      prompt: "do it",
      model: "m",
      started_at: "2026-06-27T00:00:00Z",
    },
  };
  const update = (state: string, at: string, over = {}): AcpEvent => ({
    SubagentUpdated: {
      at,
      subagent: {
        session_id: "child-1",
        parent_session_id: "root",
        parent_tool_call_id: "task-1",
        state,
        cancel_capable: true,
        ...over,
      },
    } as Extract<AcpEvent, { SubagentUpdated: unknown }>["SubagentUpdated"],
  });
  const run = (...events: AcpEvent[]) => events.reduce((s, e, i) => ev(s, i + 1, e), emptyAcpState());

  it("maps the state onto the matching background agent, including idle then running again", () => {
    const agentAfter = (...events: AcpEvent[]) => run(launched, ...events).backgroundAgents[0];
    expect(agentAfter(update("requires_action", "t1"))).toMatchObject({ status: "requires_action", endedAt: null });
    expect(agentAfter(update("unknown", "t1"))).toMatchObject({ status: "unknown", endedAt: null });
    expect(agentAfter(update("idle", "t1", { stop_reason: "end_turn" }))).toMatchObject({
      status: "completed",
      endedAt: "t1",
    });
    expect(agentAfter(update("idle", "t1", { stop_reason: "error", error: "Authentication required" }))).toMatchObject({
      status: "error",
      endedAt: "t1",
      error: "Authentication required",
      warning: null,
    });
    // A later idle keeps the first end time; running again reopens the agent.
    const twice = agentAfter(update("idle", "t1"), update("idle", "t2"));
    expect(twice.endedAt).toBe("t1");
    expect(agentAfter(update("idle", "t1"), update("running", "t2"))).toMatchObject({
      status: "running",
      endedAt: null,
    });
  });
});

describe("applyEvent / background tasks", () => {
  const start = (id: string, workflow?: { run_id: string; name: string }) =>
    ({
      BackgroundTaskStarted: { task_id: id, description: `cmd ${id}`, workflow, started_at: "2026-11-06T10:00:00Z" },
    }) as AcpEvent;
  const end = (id: string, extra: object = {}) =>
    ({ BackgroundTaskFinished: { task_id: id, ended_at: "2026-11-06T10:01:00Z", ...extra } }) as AcpEvent;

  it("records how each task ended, never rewrites a terminal record and prunes only finished ones", () => {
    let seq = 0;
    let state = [start("run"), start("wf", { run_id: "wf_1", name: "drafts" })].reduce(
      (s, e) => ev(s, ++seq, e),
      emptyAcpState(),
    );
    expect(state.backgroundTasks.map((t) => [t.taskId, t.command, t.status])).toEqual([
      ["run", "cmd run", "running"],
      ["wf", "drafts", "running"],
    ]);

    const cases = [
      ["legacy finish", {}, "completed", null],
      ["running is not terminal", { status: "running" }, "completed", null],
      ["failed", { status: "failed", exit_code: 2 }, "failed", 2],
      ["stopped", { status: "stopped" }, "stopped", null],
      ["killed", { status: "killed", exit_code: -9 }, "killed", -9],
    ] as const;
    for (const [label, extra, status, exitCode] of cases) {
      let s = ev(state, ++seq, start(label));
      s = ev(s, ++seq, end(label, extra));
      s = ev(s, ++seq, end(label, { status: "killed", exit_code: 1 }));
      expect(
        s.backgroundTasks.find((t) => t.taskId === label),
        label,
      ).toMatchObject({
        status,
        exitCode,
        endedAt: "2026-11-06T10:01:00Z",
      });
    }
    expect(isVisiblyBusy(state)).toBe(true);
    state = ev(state, ++seq, end("run"));
    state = ev(state, ++seq, end("wf"));
    expect(isVisiblyBusy(state)).toBe(false);

    state = ev(state, ++seq, start("open"));
    for (let i = 0; i < MAX_FINISHED_BACKGROUND_TASKS + 3; i++) {
      state = ev(state, ++seq, start(`t${i}`));
      state = ev(state, ++seq, end(`t${i}`));
    }
    const shells = shellTasks(state.backgroundTasks);
    expect(shells).toHaveLength(MAX_FINISHED_BACKGROUND_TASKS + 1);
    expect(runningIds(state)).toEqual(["open"]);
    expect(shells[1]!.taskId).toBe("t3");
  });

  it("keeps a finish a stale snapshot would reopen, but lets a reused task id restart", () => {
    const run = (startedAt: string, status: "running" | "failed" = "running") =>
      reducedState({
        background_tasks: [{ task_id: "a", command: "cmd", started_at: startedAt, status }],
      });
    let state = ev(emptyAcpState(), 1, start("a"));
    state = ev(state, 2, end("a"));

    const stale = applyReducedState(state, run("2026-11-06T10:00:00Z"));
    expect(stale.backgroundTasks[0]).toMatchObject({ status: "completed", endedAt: "2026-11-06T10:01:00Z" });

    const reused = applyReducedState(state, run("2026-11-06T11:00:00Z"));
    expect(reused.backgroundTasks[0]).toMatchObject({ status: "running", startedAt: "2026-11-06T11:00:00Z" });

    const finished = applyReducedState(emptyAcpState(), run("2026-11-06T11:00:00Z", "failed"));
    expect(finished.backgroundTasks[0]).toMatchObject({ status: "failed" });
  });
});

describe("applyEvent / workflow runs", () => {
  it("records a workflow run by its tool call and tags its agents", () => {
    const events: AcpEvent[] = [
      {
        BackgroundTaskStarted: {
          task_id: "wfx",
          tool_call_id: "toolu_wf",
          description: "drafts",
          workflow: { run_id: "wf_1", name: "drafts", summary: "Draft five issues" },
        },
      },
      {
        BackgroundAgentLaunched: {
          agent_id: "a1",
          tool_call_id: "toolu_wf",
          description: "draft:one",
          prompt: "",
          model: "",
          workflow: { run_id: "wf_1", name: "drafts", phase: "Draft" },
          started_at: "2026-10-29T19:42:10Z",
        },
      },
      { BackgroundTaskStarted: { task_id: "bash1", tool_call_id: "toolu_bash", description: "" } },
    ];
    const state = events.reduce((s, e, i) => ev(s, i + 1, e), emptyAcpState());
    expect(state.workflowRuns).toEqual({ toolu_wf: { taskId: "wfx", name: "drafts", summary: "Draft five issues" } });
    expect(runningIds(state)).toEqual(["wfx", "bash1"]);
    expect(state.backgroundAgents[0]).toMatchObject({
      toolCallId: "toolu_wf",
      workflow: { run_id: "wf_1", name: "drafts", phase: "Draft" },
    });
  });
});

describe("transcriptRowToActivity (Tier 4 wire mapping)", () => {
  it("carries the sending plugin of a user prompt and omits it otherwise", () => {
    const base = { id: "u-1", group_id: "g-1", kind: "user_prompt" as const, at: "2026-01-01T00:00:00Z", text: "hi" };
    for (const [outcome, label] of [
      ["refused", { notSent: true }],
      ["unknown", { outcomeUnknown: true }],
    ] as const)
      expect(
        transcriptRowToActivity(
          { ...base, prompt_seq: 4, handoff_failure: { outcome, reason: "r", attempt: 4 } },
          "s-1",
        ),
      ).toMatchObject({
        ...label,
        promptSeq: 4,
        sendFailure: "r",
      });
    expect(transcriptRowToActivity({ ...base, origin_plugin: "cron" }, "s-1").originPlugin).toBe("cron");
    expect("originPlugin" in transcriptRowToActivity(base, "s-1")).toBe(false);
    expect(transcriptRowToActivity({ ...base, origin_session: "s-2" }, "s-1").originSession).toBe("s-2");
    expect("originSession" in transcriptRowToActivity(base, "s-1")).toBe(false);
  });
});

describe("patchServerRow (Tier 4 delta Patch)", () => {
  it("replaces the row by id, or appends when the id is not present", () => {
    const existing = [{ id: "start-a", kind: "tool_start" as const, text: "Bash", toolCallId: "a", at: "t" }];
    const patched = patchServerRow(existing, {
      id: "start-a",
      kind: "tool_start",
      text: "Terminal",
      toolCallId: "a",
      at: "t",
    });
    expect(patched[0]!.text).toBe("Terminal");
    const appended = patchServerRow(existing, { id: "msg-9", kind: "message", text: "hi", at: "t" });
    expect(appended.map((r) => r.id)).toEqual(["start-a", "msg-9"]);
  });
});

describe("operation failure evidence", () => {
  it("does not reopen a failed turn on unowned thinking in raw replay", () => {
    let state = ev(emptyAcpState(), 1, { UserPromptSent: { text: "first" } });
    state = ev(state, 2, { PromptRuntimeError: { message: "request failed" } });
    state = ev(state, 3, { Stopped: { reason: "prompt_failed" } });
    state = reducer(state, { kind: "clear_error" });
    state = ev(state, 4, { IntegrationLost: { reason: { kind: "proxy_exited" } } });
    state = ev(state, 5, { Stopped: { reason: "runner_control_lost" } });
    state = ev(state, 6, { AcpSessionAssigned: { acp_session_id: "same-native-history" } });
    state = ev(state, 7, "ThinkingStarted");
    state = ev(state, 8, { AgentThoughtChunk: { text: "late output" } });
    expect(state.serverTurnActive).toBe(false);
    expect(state.turnActive).toBe(false);
    state = ev(state, 9, { UserPromptSent: { text: "second" } });
    expect(state.turnActive).toBe(true);
  });
});

describe("mergeSnapshotRows", () => {
  const msg = (id: string, text = id) => ({ id, kind: "message" as const, text, at: "2026-01-01T00:00:00Z" });
  const ids = (rows: { id: string }[]) => rows.map((r) => r.id);

  it("places unseen rows relative to the snapshot order, without duplicates", () => {
    const existing = [msg("c"), msg("d")];
    expect(mergeSnapshotRows(existing, [])).toBe(existing);
    const merged = mergeSnapshotRows(existing, [msg("a"), msg("b"), msg("c", "new"), msg("x"), msg("d"), msg("e")]);
    expect(ids(merged)).toEqual(["c", "x", "d", "e"]);
    expect(merged[0]!.text).toBe("new");
  });

  it("keepExisting leaves matched rows untouched but still inserts unseen later rows", () => {
    const merged = mergeSnapshotRows([msg("c", "full")], [msg("a"), msg("c", "partial"), msg("d")], true);
    expect(ids(merged)).toEqual(["c", "d"]);
    expect(merged[0]!.text).toBe("full");
  });
});

describe("mergeToolPresentation", () => {
  const agent = { label: "agent" };
  const synthesized = { label: "synth", synthesized: true as const };
  it("lets the newer header win, but never a synthesized one over the agent's", () => {
    expect(mergeToolPresentation({ label: "new" }, agent)).toEqual({ label: "new" });
    expect(mergeToolPresentation(synthesized, agent)).toBe(agent);
    expect(mergeToolPresentation(synthesized, synthesized)).toBe(synthesized);
    expect(mergeToolPresentation(undefined, agent)).toBe(agent);
  });
});

describe("operation failure evidence", () => {
  it("keeps legacy provenance unknown and retains a failed turn without a startup failure", () => {
    for (const evidence of [undefined, null] as const) {
      let state = ev(emptyAcpState(), 1, { UserPromptSent: { text: "first", prompt_id: "p1" } });
      state = ev(state, 2, { PromptRuntimeError: { message: "request failed", evidence } });
      state = ev(state, 3, { Stopped: { reason: "prompt_failed" } });
      expect(state.lastError).toBe("request failed");
      expect(state.lastErrorEvidence).toBeNull();
      expect(state.startupError).toBeNull();
      expect(state.turnActive).toBe(false);
      expect(state.workerStopped).toBe(false);
    }
  });

  it("adopts typed metadata without duplicating the diagnostic and clears it on the next authoritative prompt", () => {
    const evidence = {
      source: "local_prompt_result",
      operation: "prompt",
      runtime: "unknown",
      blocking_scope: "operation",
      reported_code: -32603,
      observed_at_ms: 100,
      generation: { acp_worker: 7 },
    } as const;
    let state = ev(emptyAcpState(), 1, { PromptRuntimeError: { message: "request failed", evidence } });
    state = ev(state, 2, { Stopped: { reason: "prompt_failed" } });
    expect(state.lastErrorEvidence).toEqual(evidence);
    state = applyReducedState(state, reducedState({ operation_error: evidence, turn_active: false }));
    expect(state.lastError).toBe("request failed");
    expect(state.lastErrorEvidence).toEqual(evidence);
    state = ev(state, 3, { AcpSessionAssigned: { acp_session_id: "same-native-history" } });
    expect(state.lastError).toBe("request failed");
    expect(state.lastErrorEvidence).toEqual(evidence);
    const retrying = reducer(state, { kind: "user_prompt", text: "second", id: "p2" });
    expect(retrying.lastError).toBe("request failed");
    expect(retrying.lastErrorEvidence).toEqual(evidence);
    state = retrying;
    state = ev(state, 4, { UserPromptSent: { text: "second", prompt_id: "p2" } });
    expect(state.lastError).toBeNull();
    expect(state.lastErrorEvidence).toBeNull();
    expect(state.turnActive).toBe(true);
  });
});

describe("current native snapshot authority", () => {
  const loss = { source: "native", cause: "stdout_eof", phase: "established" } as const;
  const snapshot = (state: AcpState, seq: number, over: Partial<ReducedState> = {}) =>
    applyReducedState(state, reducedState({ connection_ready: true, ...over }), [], seq);

  it("keeps a prompt sign-in refusal when the first ready snapshot arrives", () => {
    const refused = ev(emptyAcpState(), 1, {
      AgentStartupError: { message: "Agent refused the prompt", cause: { kind: "auth_required" } },
    });
    const ready = snapshot(refused, 1);
    expect(nativeInputAvailable(ready)).toBe(true);
    expect(ready.startupError).toBe("Agent refused the prompt");
    expect(ready.startupCause?.kind).toBe("auth_required");

    const next = ev(ready, 2, { UserPromptSent: { text: "try again", prompt_id: "retry" } });
    expect(next.startupError).toBeNull();
    expect(next.startupCause).toBeNull();
  });

  it("uses only current projections for quota parks, including same-sequence refreshes", () => {
    let state = ev(emptyAcpState(), 1, { Stopped: { reason: "rate_limit_exhausted_retries" } });
    expect(state.rateLimitParked).toBeNull();
    state = snapshot(state, 4, { rate_limit_park: "exhausted" });
    expect(state.rateLimitRetriesExhausted).toBe(true);
    state = snapshot(state, 4, { rate_limit_park: "armed" });
    expect(state.rateLimitRetriesExhausted).toBe(false);
    expect(snapshot(state, 3, { rate_limit_park: "none" }).rateLimitParked).toBe(true);
    expect(snapshot(state, 4, { rate_limit_park: "none" }).rateLimitParked).toBe(false);
    expect(snapshot(state, 4).rateLimitParked).toBeNull();
    expect(revokeNativeAuthority(state).rateLimitParked).toBeNull();
  });

  it("requires a genuine current receipt, including a valid seq-zero first snapshot", () => {
    let state = ev(emptyAcpState(), 1, { AcpSessionAssigned: { acp_session_id: "cached", connection_ready: true } });
    expect(nativeInputAvailable(state)).toBe(false);
    expect(canSubmitPromptIntent(state)).toBe(false);
    state = snapshot(emptyAcpState(), 0);
    expect(nativeInputAvailable(state)).toBe(true);
    expect(canSubmitPromptIntent(state)).toBe(true);
    for (const connection_ready of [undefined, null, false]) {
      const unknown = snapshot(emptyAcpState(), 0, { connection_ready });
      expect(nativeInputAvailable(unknown)).toBe(false);
      expect(canSubmitPromptIntent(unknown)).toBe(false);
    }
    expect(nativeInputAvailable(applyReducedState(emptyAcpState(), reducedState({ connection_ready: true })))).toBe(
      false,
    );
  });

  it("permits only the explicit current governor to submit an unknown-channel wake intent", () => {
    const parked = snapshot(emptyAcpState(), 0, { connection_ready: false, prompt_wake_eligible: true });
    expect(nativeInputAvailable(parked)).toBe(false);
    expect(canSubmitPromptIntent(parked)).toBe(true);
    const refused = snapshot(parked, 0, {
      connection_ready: false,
      prompt_wake_eligible: true,
      connection_unavailable: loss,
    });
    expect(canSubmitPromptIntent(refused)).toBe(false);
    expect(canSubmitPromptIntent(revokeNativeAuthority(parked))).toBe(false);
  });

  it("accepts authoritative same-sequence refreshes and rejects older snapshots and raw overrides", () => {
    let state = snapshot(emptyAcpState(), 10, { connection_ready: false, connection_unavailable: loss });
    state = snapshot(state, 10);
    expect(nativeInputAvailable(state)).toBe(true);
    state = ev(state, 9, { AcpConnectionUnavailable: loss });
    expect(nativeInputAvailable(state)).toBe(true);
    expect(state.connectionUnavailable).toBeNull();
    state = snapshot(state, 9, { connection_ready: false, connection_unavailable: loss });
    expect(nativeInputAvailable(state)).toBe(true);
    state = ev(state, 11, { AcpConnectionUnavailable: loss });
    expect(nativeInputAvailable(state)).toBe(false);
    expect(state.connectionUnavailable).toBeNull();
    state = ev(state, 12, { AcpSessionAssigned: { acp_session_id: "backfill", connection_ready: true } });
    expect(nativeInputAvailable(state)).toBe(false);
    expect(state.connectionUnavailableNotice).toEqual(loss);
    state = snapshot(state, 12);
    expect(nativeInputAvailable(state)).toBe(true);
    expect(state.connectionUnavailableNotice).toEqual(loss);
  });

  it("does not let covered history reopen the current turn or suppress its prompt echo", () => {
    let state = snapshot(emptyAcpState(), 10);
    state = reducer(state, { kind: "user_prompt", id: "mine", text: "explicit prompt" });
    state = { ...state, lastError: "previous failed request" };
    state = snapshot(state, 20, { turn_active: false });
    state = ev(state, 11, { UserPromptSent: { text: "explicit prompt", prompt_id: "mine" } });
    expect(state.inflightPromptIds).toEqual([]);
    expect(state.turnActive).toBe(false);
    expect(state.lastError).toBeNull();
    state = ev(state, 12, "ThinkingStarted");
    expect(state.turnActive).toBe(false);
    expect(state.thinking).toBe(false);
  });

  it.each(["available", "lost"] as const)(
    "uses the historical turn for steered replay metadata behind a current %s header",
    (availability) => {
      let state = ev(emptyAcpState(), 1, {
        PromptCapabilities: { image: false, audio: false, embedded_context: false, steering: true },
      });
      state = ev(state, 2, { UserPromptSent: { text: "first turn" } });
      delete state.replayTurnActive; // Existing caches have only their raw-cursor serverTurnActive.
      state = snapshot(state, 20, {
        connection_ready: availability === "available",
        connection_unavailable: availability === "lost" ? loss : null,
        turn_active: availability === "available",
      });
      const visibleTurn = state.turnActive;
      state = ev(state, 11, { Stopped: { reason: "rate_limit_exhausted_retries" } });
      state = ev(state, 12, { Stopped: { reason: "rate_limited" } });
      expect(state.turnActive).toBe(visibleTurn);
      state = ev(state, 13, { UserPromptSent: { text: "genuine next turn" } });
      expect(state.turnActive).toBe(visibleTurn);
      // A subsequent actual steered continuation must keep its current-turn metadata.
      state = ev(state, 14, { MonitorArmed: { description: "same-turn monitor" } });
      state = ev(state, 15, { UserPromptSent: { text: "steered continuation" } });
      expect(state.monitorArmed).toBe(true);
      expect(state.monitorDescription).toBe("same-turn monitor");
      expect(state.turnActive).toBe(visibleTurn);
      expect(nativeInputAvailable(state)).toBe(availability === "available");
      expect(state.pendingApprovals).toEqual([]);
      expect(state.pendingElicitations).toEqual([]);
    },
  );

  it.each(["approval", "elicitation"] as const)("settles only a matching covered %s acknowledgement", (kind) => {
    const card = { nonce: "current", requested_at: "2026-01-01T00:00:00Z" };
    let state = snapshot(
      emptyAcpState(),
      10,
      kind === "approval"
        ? { pending_approvals: [{ ...card, tool_call: tc("t"), destructive: false }] }
        : { pending_elicitations: [{ ...card, mode: "form", message: "pick", questions: [], resolved: null }] },
    );
    state = reducer(state, { kind: "error", message: "resolution failed", target: { kind, nonce: "current" } });
    state = ev(state, 1, { UserPromptSent: { text: "historical prompt" } });
    expect(state.interactionError?.message).toBe("resolution failed");
    const resolution = (nonce: string): AcpEvent =>
      kind === "approval"
        ? { ApprovalResolved: { nonce, decision: "Allow" } }
        : { ElicitationResolved: { nonce, outcome: "Declined" } };
    state = ev(state, 2, resolution("different"));
    expect(state.interactionError?.message).toBe("resolution failed");
    state = ev(state, 3, resolution("current"));
    expect(state.interactionError).toBeNull();
    expect(nativeInputAvailable(state)).toBe(true);
    expect(kind === "approval" ? state.pendingApprovals : state.pendingElicitations).toMatchObject([card]);
    state = snapshot(state, 11);
    expect(state.pendingApprovals).toEqual([]);
    expect(state.pendingElicitations).toEqual([]);
  });

  it.each(["available", "lost", "governed"] as const)(
    "replays snapshot-absent fields behind a %s header without replacing its current controls",
    (availability) => {
      const approval = { nonce: "current-a", tool_call: tc("current-t"), destructive: false, requested_at: "t" };
      const evidence = {
        source: "runner_completion",
        operation: "prompt",
        runtime: "unknown",
        observed_at_ms: 100,
      } as const;
      const option = { id: "model", name: "Model", category: "model", current_value: "m", options: [] };
      const history: AcpEvent[] = [
        { UserPromptSent: { text: "old turn", prompt_id: "old" } },
        { PromptCapabilities: { image: true, audio: false, embedded_context: true, steering: true } },
        { ConfigOptionsUpdated: { options: [option] } },
        { ConfigOptionSwitchFailed: { config_id: "model", value: "bad", reason: "unsupported" } },
        { ModeSwitchFailed: { mode_id: "bad", reason: "unsupported" } },
        { UsageUpdated: { usage: { used: 10, size: 100, cost: { amount: 3, currency: "USD" } } } },
        "ConversationCompacted",
        { UsageUpdated: { usage: { used: 5, size: 100, cost: { amount: 7, currency: "USD" } } } },
        { WakeupScheduled: { at: "2099-01-01T00:00:00Z", reason: "follow up" } },
        { MonitorArmed: { description: "watch" } },
        { ToolCallStarted: { tool_call: tc("old-t") } },
        { Stopped: { reason: "rate_limit_exhausted_retries" } },
        { Stopped: { reason: "rate_limited" } },
        { SessionContextReset: { reason: "stored context unavailable" } },
        { CancelRequested: { escalates_at: "2099-01-01T00:01:00Z" } },
        {
          BackgroundAgentLaunched: {
            agent_id: "bg",
            tool_call_id: "bg-t",
            description: "inspect",
            prompt: "inspect",
            model: "m",
            started_at: "2026-01-01T00:00:00Z",
          },
        },
        { BackgroundAgentProgress: { agent_id: "bg", status: "running", tool_count: 2, at: "2026-01-01T00:00:01Z" } },
        {
          BackgroundAgentCompleted: {
            agent_id: "bg",
            status: "completed",
            result: "done",
            ended_at: "2026-01-01T00:00:02Z",
          },
        },
        { PromptRejected: { text: "old rejection", reason: "busy" } },
        { PromptRuntimeError: { message: "old diagnostic" } },
        { AgentStartupError: { message: "old startup diagnostic" } },
        { AcpConnectionUnavailable: loss },
        { SessionNotice: { severity: "warning", title: "old notice" } },
        { BackgroundTaskStarted: { task_id: "old-task", description: "old task" } },
        { CurrentModeChanged: { current_mode_id: "old-mode" } },
        { AgentSwitched: { from: "claude", to: "codex", reason: "user" } },
        "SessionCleared",
      ];
      let raw: AcpState = { ...emptyAcpState(), pendingConfigOption: { configId: "model", value: "m" } };
      let covered = snapshot(raw, 100, {
        connection_ready: availability === "available",
        connection_unavailable: availability === "lost" ? loss : null,
        prompt_wake_eligible: availability === "governed",
        turn_active: availability === "available",
        pending_approvals: [approval],
        operation_error: evidence,
        background_tasks: [{ task_id: "current-task", command: "test", status: "running" }],
      });
      const current = covered;
      // Qualified current loss legitimately retires an impossible pending config.
      raw = { ...raw, pendingConfigOption: covered.pendingConfigOption };
      // Check replay-only fields after every intermediate event, including
      // config acknowledgement and context cost boundaries.
      const replayFields = [
        "configOptions",
        "pendingConfigOption",
        "sessionUsage",
        "usageBaseline",
        "compactionReminderDismissed",
        "promptCapabilities",
        "rateLimitRetriesExhausted",
        "rateLimitParked",
        "startupError",
        "lastError",
        "promptSeq",
        "nextWakeupAt",
        "nextWakeupReason",
        "monitorArmed",
        "monitorWorkSeen",
        "monitorDescription",
        "contextPrimerAvailable",
        "backgroundAgents",
        "cancelEscalatesAt",
        "dismissedNoticeIds",
      ] as const;
      history.forEach((event, index) => {
        raw = ev(raw, index + 1, event);
        covered = ev(covered, index + 1, event);
        for (const field of replayFields) expect(covered[field], field).toEqual(raw[field]);
        for (const field of ["modeSwitchFailed", "lastAgentSwitch"] as const) {
          const expected = raw[field];
          if (expected) expect(covered[field]).toEqual({ ...expected, at: expect.any(String) });
          else expect(covered[field]).toBeNull();
        }
        expect(covered.rejectedPrompts.map(({ id, text, reason }) => ({ id, text, reason }))).toEqual(
          raw.rejectedPrompts.map(({ id, text, reason }) => ({ id, text, reason })),
        );
        expect(covered.connectionReady).toBe(current.connectionReady);
        expect(covered.connectionUnavailable).toEqual(current.connectionUnavailable);
        expect(covered.promptWakeEligible).toBe(current.promptWakeEligible);
        expect(covered.turnActive).toBe(current.turnActive);
        expect(covered.pendingApprovals).toEqual(current.pendingApprovals);
        expect(covered.lastErrorEvidence).toEqual(evidence);
        expect(covered.sessionNotices).toEqual(current.sessionNotices);
        expect(runningIds(covered)).toEqual(["current-task"]);
      });
      expect(ev(covered, history.length, history[history.length - 1]!)).toBe(covered);
    },
  );

  it("preserves live responders across ordinary failure, but actual scoped loss retires impossible controls", () => {
    const approval = { nonce: "a", tool_call: tc("t"), destructive: false, requested_at: "t" };
    const elicitation = {
      mode: "form" as const,
      nonce: "e",
      message: "pick",
      questions: [],
      requested_at: "t",
      resolved: null,
    };
    let state = snapshot(emptyAcpState(), 0, { pending_approvals: [approval], pending_elicitations: [elicitation] });
    state = ev(state, 1, { PromptRuntimeError: { message: "request failed" } });
    state = ev(state, 2, { Stopped: { reason: "prompt_failed" } });
    expect(nativeInputAvailable(state)).toBe(true);
    expect(state.pendingApprovals).toEqual([approval]);
    expect(state.pendingElicitations).toEqual([elicitation]);
    const retrying = reducer(state, { kind: "user_prompt", id: "retry", text: "second" });
    expect(retrying.lastError).toBe("request failed");
    state = snapshot(retrying, 3, {
      connection_ready: false,
      connection_unavailable: loss,
      pending_approvals: [approval],
      pending_elicitations: [elicitation],
    });
    expect(state.pendingApprovals).toEqual([]);
    expect(state.pendingElicitations).toEqual([]);
    expect(state.lastError).toBe("request failed");
    expect(state.workerStopped).toBe(false);
  });

  it("keeps retained native work on management refusal without granting controls", () => {
    const approval = { nonce: "a", tool_call: tc("t"), destructive: false, requested_at: "t" };
    const elicitation = {
      mode: "form" as const,
      nonce: "e",
      message: "pick",
      questions: [],
      requested_at: "t",
      resolved: null,
    };
    const refusal = { source: "runner_record", cause: "control_protocol_unknown", phase: "establishing" } as const;
    const unobserved = snapshot({ ...emptyAcpState(), inflightPromptIds: ["local-only"] }, 9, {
      connection_ready: false,
      connection_unavailable: refusal,
      turn_active: false,
    });
    expect(unobserved.turnActive).toBe(false);
    expect(nativeInputAvailable(unobserved)).toBe(false);
    expect(canSubmitPromptIntent(unobserved)).toBe(false);
    let state = snapshot(emptyAcpState(), 10, {
      connection_ready: false,
      connection_unavailable: refusal,
      turn_active: true,
      in_flight_tool: tc("t"),
      pending_approvals: [approval],
      pending_elicitations: [elicitation],
    });
    expect(state.turnActive).toBe(true);
    expect(state.serverTurnActive).toBe(true);
    expect(state.inFlightTool?.id).toBe("t");
    expect(state.pendingApprovals).toEqual([approval]);
    expect(state.pendingElicitations).toEqual([elicitation]);
    expect(nativeInputAvailable(state)).toBe(false);
    expect(canSubmitPromptIntent(state)).toBe(false);
    state = ev(state, 1, { UserPromptSent: { text: "retained" } });
    state = ev(state, 2, { AcpConnectionUnavailable: refusal });
    expect(state.replayTurnActive).toBe(true);
    expect(state.turnActive).toBe(true);
    state = snapshot(state, 11, {
      connection_ready: false,
      connection_unavailable: loss,
      turn_active: true,
      pending_approvals: [approval],
      pending_elicitations: [elicitation],
    });
    expect(state.turnActive).toBe(false);
    expect(state.pendingApprovals).toEqual([]);
    expect(state.pendingElicitations).toEqual([]);
  });
});

describe("current shared recovery projection", () => {
  const recovery: SessionRecovery = {
    reason: "operation_failed",
    diagnostic: "Safe original failure",
    evidence: null,
    runtime: "acp_transport_ready",
    work_in_progress: false,
    uncertainty: "Delivery may be ambiguous.",
    guidance: "Observe the same retained conversation.",
    actions: { attach: true, retry_operation: false, restart_same: false, stop: true, fresh: false },
    expected: "opaque-selection",
    observe_expected: null,
  };
  const snapshot = (state: AcpState, seq: number, projection: Partial<ReducedState>) =>
    applyReducedState(state, reducedState({ connection_ready: true, ...projection }), [], seq);

  it("restores a cold-open diagnostic from the server, not replay or session opening", () => {
    let state = snapshot(emptyAcpState(), 10, { recovery });
    expect(state.recovery).toEqual(recovery);
    expect(state.lastError).toBe(recovery.diagnostic);
    state = ev(state, 5, { AcpSessionAssigned: { acp_session_id: "same-native-history" } });
    expect(state.recovery).toEqual(recovery);
    expect(state.lastError).toBe(recovery.diagnostic);
    state = reducer(state, { kind: "user_prompt", id: "explicit-new", text: "New composition" });
    expect(state.lastError).toBe(recovery.diagnostic);
    expect(state.recoveryNotice?.diagnostic).toBe(recovery.diagnostic);
  });

  it("revokes missing, disconnected and newer-uncovered permissions without erasing the failure", () => {
    const live = snapshot(emptyAcpState(), 10, { recovery });
    for (const state of [revokeNativeAuthority(live), snapshot(live, 10, {}), ev(live, 11, "ThinkingStarted")]) {
      expect(state.recovery).toBeNull();
      expect(state.recoveryNotice?.diagnostic).toBe(recovery.diagnostic);
      expect(state.lastError).toBe(recovery.diagnostic);
    }
    const stale = snapshot(live, 9, { recovery: { ...recovery, expected: "old" } });
    expect(stale.recovery?.expected).toBe(recovery.expected);
  });

  it("does not let history-only recovery grant current actions or disturb Original custody", () => {
    const historical = applyReducedState(emptyAcpState(), reducedState({ recovery }));
    expect(historical.recovery).toBeNull();
    expect(historical.recoveryNotice?.diagnostic).toBe(recovery.diagnostic);
    const current = snapshot(emptyAcpState(), 10, {
      recovery,
      connection_ready: false,
      original_decision_nonces: ["original-exact-nonce"],
    });
    expect(current.originalDecisionNonces).toEqual(["original-exact-nonce"]);
    expect(nativeInputAvailable(current)).toBe(false);
    expect(current.recovery?.actions.stop).toBe(true);
  });

  it("preserves current channel-loss evidence across a covered clear and retains it after disconnect", () => {
    const loss = { source: "native", cause: "stdout_eof", phase: "established" } as const;
    const lost: SessionRecovery = {
      ...recovery,
      reason: "channel_unavailable",
      runtime: "acp_transport_closed",
      evidence: {
        source: "runner_completion",
        operation: "prompt",
        runtime: "acp_transport_closed",
        origin: "acp_transport",
        blocking_scope: "runtime",
        observed_at_ms: 10,
      },
    };
    let state = snapshot(emptyAcpState(), 10, {
      connection_unavailable: loss,
      operation_error: lost.evidence,
      recovery: lost,
      lifecycle_runs: [{ run_id: "current-workflow" }],
    });
    state = ev(state, 9, "SessionCleared");
    expect(state.connectionUnavailable).toEqual(loss);
    expect(state.lastErrorEvidence).toEqual(lost.evidence);
    expect(state.recovery).toEqual(lost);
    expect(state.lifecycleRuns.map((run) => run.runId)).toEqual(["current-workflow"]);
    expect(nativeInputAvailable(state)).toBe(false);
    expect(state.workerStopped).toBe(false);

    state = revokeNativeAuthority(state);
    expect(state.connectionUnavailable).toBeNull();
    expect(state.connectionUnavailableNotice).toEqual(loss);
    expect(state.recovery).toBeNull();
    expect(state.recoveryNotice).toEqual(lost);
  });

  it("retires the failure only when a current superseding projection arrives, never from stale replay", () => {
    let state = snapshot(emptyAcpState(), 10, { recovery });
    state = snapshot(state, 11, { recovery: null });
    expect(state.recovery).toBeNull();
    expect(state.recoveryNotice).toBeNull();
    expect(state.lastError).toBeNull();
    state = ev(state, 9, { PromptRuntimeError: { message: "older failure" } });
    expect(state.lastError).toBeNull();
    expect(state.recoveryNotice).toBeNull();
  });
});
