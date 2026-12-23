import { describe, expect, it } from "vitest";
import { reducer } from "../hooks/acpSession/reducer";

import {
  applyEvent,
  applyReducedState,
  emptyAcpState,
  isVisiblyBusy,
  mergePrependedActivity,
  mergeServerRows,
  mergeSnapshotRows,
  mergeToolPresentation,
  patchServerRow,
  MAX_FINISHED_BACKGROUND_TASKS,
  shellTasks,
  transcriptRowToActivity,
  type AcpEvent,
  type AcpState,
  type ConfigOptionDescriptor,
  type ReducedState,
  type ToolCall,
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

describe("mergeServerRows / repeated tool_start", () => {
  it("clears output_redacted when the repeated start sets it false", () => {
    const start = (output_redacted?: boolean) => ({
      id: "start-a",
      kind: "tool_start" as const,
      text: "advisor",
      toolCallId: "a",
      at: "2026-05-12T00:00:00Z",
      tool: {
        id: "a",
        name: "advisor",
        kind: "other",
        args_preview: "{}",
        started_at: "2026-05-12T00:00:00Z",
        output_redacted,
      },
    });
    const marked = mergeServerRows([], [start(true)]);
    expect(marked[0]!.tool!.output_redacted).toBe(true);
    expect(mergeServerRows(marked, [start(false)])[0]!.tool!.output_redacted).toBe(false);
  });

  it("keeps output_redacted when the repeated start does not carry it", () => {
    const start = (output_redacted?: boolean) => ({
      id: "start-a",
      kind: "tool_start" as const,
      text: "advisor",
      toolCallId: "a",
      at: "2026-05-12T00:00:00Z",
      tool: {
        id: "a",
        name: "advisor",
        kind: "other",
        args_preview: "{}",
        started_at: "2026-05-12T00:00:00Z",
        output_redacted,
      },
    });
    const marked = mergeServerRows([], [start(true)]);
    expect(mergeServerRows(marked, [start()])[0]!.tool!.output_redacted).toBe(true);
  });

  it("keeps the older real start's marker when the tail holds a placeholder start", () => {
    const at = "2026-05-12T00:00:00Z";
    const start = (name: string, output_redacted?: boolean) => ({
      id: "start-a",
      kind: "tool_start" as const,
      text: name,
      toolCallId: "a",
      at,
      tool: { id: "a", name, kind: "other", args_preview: "{}", started_at: at, output_redacted },
    });
    const merged = mergePrependedActivity([start("advisor", true)], [start("tool call")]);
    expect(merged[0]!.tool!.output_redacted).toBe(true);
  });

  it.each<[boolean | undefined, boolean | undefined, boolean | undefined]>([
    [false, true, false],
    [true, false, true],
    [undefined, true, true],
  ])("a real newer start marker %s beats the older page's %s", (newer, older, want) => {
    const at = "2026-05-12T00:00:00Z";
    const start = (output_redacted?: boolean) => ({
      id: "start-a",
      kind: "tool_start" as const,
      text: "advisor",
      toolCallId: "a",
      at,
      tool: { id: "a", name: "advisor", kind: "other", args_preview: "{}", started_at: at, output_redacted },
    });
    const merged = mergePrependedActivity([start(older)], [start(newer)]);
    expect(merged[0]!.tool!.output_redacted).toBe(want);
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
