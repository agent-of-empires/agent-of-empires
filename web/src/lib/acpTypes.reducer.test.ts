import { describe, expect, it } from "vitest";
import { reducer } from "../hooks/acpSession/reducer";

import {
  applyEvent,
  applyReducedState,
  emptyAcpState,
  isVisiblyBusy,
  mergeServerRows,
  mergeSnapshotRows,
  patchServerRow,
  MAX_FINISHED_BACKGROUND_TASKS,
  shellTasks,
  summarizeAnswers,
  transcriptRowToActivity,
  type AcpEvent,
  type AcpState,
  type Elicitation,
  type FormElicitation,
  type ReducedState,
  type ActivityRow,
  type ToolCall,
} from "./acpTypes";
import { fromInline } from "../components/acp/subagents/model";
import { workflowRunning } from "../components/acp/backgroundAgentsContext";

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

  it("keeps omitted cold fields at their current value", () => {
    const seeded = applyReducedState(
      emptyAcpState(),
      reducedState({
        available_commands: [{ name: "review", description: "Review", accepts_input: false }],
        available_modes: [{ id: "plan", name: "Plan" }],
      }),
    );
    expect(seeded.availableCommands).toHaveLength(1);

    const omitted = applyReducedState(seeded, reducedState(), ["available_commands", "available_modes"]);
    expect(omitted.availableCommands).toHaveLength(1);
    expect(omitted.availableModes).toHaveLength(1);

    const cleared = applyReducedState(seeded, reducedState());
    expect(cleared.availableCommands).toHaveLength(0);
  });

  it("adopts the daemon's open background tasks, so one older than the replay window still reads busy", () => {
    // The replay window folds only the latest events, so the start of a
    // long-running task may never reach the reducer.
    const cold = applyReducedState(
      emptyAcpState(),
      reducedState({ background_tasks: [{ task_id: "t-1", command: "sleep", status: "running" }] }),
    );
    expect(runningIds(cold)).toEqual(["t-1"]);
    expect(isVisiblyBusy(cold)).toBe(true);

    // The daemon omits the field when nothing is open, which must clear it.
    const cleared = applyReducedState(cold, reducedState());
    expect(runningIds(cleared)).toEqual([]);
    expect(isVisiblyBusy(cleared)).toBe(false);
  });

  it("leaves lastSeq alone so the raw-frame dedupe still governs replay", () => {
    const seeded = { ...emptyAcpState(), lastSeq: 12 };
    expect(applyReducedState(seeded, reducedState()).lastSeq).toBe(12);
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

describe("summarizeAnswers (#2209)", () => {
  function question(field_key: string, kind: FormElicitation["questions"][number]["kind"], title?: string) {
    return { field_key, title: title ?? null, required: false, kind, options: [] };
  }
  function form(questions: FormElicitation["questions"]): Elicitation {
    return { mode: "form", nonce: "n", message: "m", questions, requested_at: "2026-01-01T00:00:00Z" };
  }

  it("renders every answer kind in question order, omitting unanswered fields and labelling untitled ones by key", () => {
    const elicitation = form([
      question("sel", "single_select", "Color"),
      question("multi", "multi_select", "Tags"),
      question("txt", "free_text", "Name"),
      question("flag_on", "boolean", "On"),
      question("flag_off", "boolean", "Off"),
      question("num", "number", "Score"),
      question("blank", "free_text"), // unanswered -> omitted
      question("question_0", "free_text"), // untitled -> field key
    ]);
    const out = summarizeAnswers(elicitation, {
      sel: "Blue",
      multi: ["a", "b"],
      txt: "Ada",
      flag_on: true,
      flag_off: false,
      num: 4,
      question_0: "hi",
    });
    expect(out).toEqual([
      { question: "Color", answer: "Blue" },
      { question: "Tags", answer: "a, b" },
      { question: "Name", answer: "Ada" },
      { question: "On", answer: "Yes" },
      { question: "Off", answer: "No" },
      { question: "Score", answer: "4" },
      { question: "question_0", answer: "hi" },
    ]);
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
  const stalledTerminal: AcpEvent = {
    BackgroundAgentCompleted: { agent_id: "a1", status: "stalled", ended_at: "2026-06-27T00:00:10Z" },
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

  it("does not reopen a completed or stalled-terminal agent on a late progress event (#4001)", () => {
    const lateProgress = progress("running", 99, "2026-06-27T00:00:20Z");
    expect(agent(launched, completed, lateProgress)[0]).toMatchObject({ status: "completed", toolCount: 0 });
    // A terminal BackgroundAgentCompleted can carry status "stalled" (the tailer's
    // own abort timeout), so the endedAt guard, not the status list, has to stop it.
    const late = agent(launched, stalledTerminal, lateProgress)[0];
    expect(late).toMatchObject({ status: "stalled", toolCount: 0, endedAt: "2026-06-27T00:00:10Z" });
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

  it("settles a text-only resume at its last update through the real reducer", () => {
    const launch: ToolCall = { id: "task-1", name: "Explore", kind: "think", args_preview: "{}", started_at: "t0" };
    const first: ActivityRow = { id: "r", kind: "tool_complete", text: "first report", at: "2026-01-01T00:02:00Z" };
    const roster = (...events: AcpEvent[]) => run(...events).subagents[0]!;
    const idle = { stop_reason: "end_turn", background: true };
    const t = (m: number) => `2026-01-01T00:0${m}:00Z`;

    const resumed = fromInline(
      launch,
      first,
      [],
      roster(
        update("running", t(1), { background: true }),
        update("idle", t(2), idle),
        update("running", t(4), { background: true }),
        update("idle", t(5), idle),
      ),
    );
    expect(resumed).toMatchObject({ status: "done", report: "", earlierReport: "first report", endedAt: t(5) });
    expect(
      roster(update("running", t(1)), update("idle", t(2), idle), update("running", t(4)), update("idle", t(5), idle))
        .runs,
    ).toBe(2);

    const once = fromInline(
      launch,
      first,
      [],
      roster(update("running", t(1), { background: true }), update("idle", t(2), idle)),
    );
    expect(once).toMatchObject({ status: "done", report: "first report", endedAt: t(2) });
    expect(once.earlierReport).toBeUndefined();
  });

  it("does not count a first run again when replay frames the snapshot already covers arrive after it", () => {
    const idle = { stop_reason: "end_turn", background: true };
    const t = (m: number) => `2026-01-01T00:0${m}:00Z`;
    const settled = run(update("running", t(1), { background: true }), update("idle", t(2), idle)).subagents[0]!;
    const { idle_since: _i, ...bare } = settled as Record<string, unknown>;
    const snapshot = reducedState({ subagents: [{ ...bare, runs: 1 }] as never });
    // Snapshot at seq 2 lands first; the replay of seq 1 and 2 follows.
    let state = applyReducedState(emptyAcpState(), snapshot, [], 2);
    state = ev(state, 1, update("running", t(1), { background: true }));
    state = ev(state, 2, update("idle", t(2), idle));
    expect(state.subagents[0]!.runs).toBe(1);
    // A real resume after the snapshot still counts.
    state = ev(state, 3, update("running", t(4), { background: true }));
    expect(state.subagents[0]!.runs).toBe(2);
  });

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

  it("counts a running or waiting child without a legacy record as background work, not the main turn", () => {
    const child = (state: string) =>
      run(update(state, "t1", { parent_tool_call_id: "msg-1" }), { Stopped: { reason: "end_turn" } });
    for (const [state, busy] of [
      ["running", true],
      ["requires_action", true],
      ["idle", false],
      ["unknown", false],
    ] as const) {
      const s = child(state);
      expect(s.turnActive, state).toBe(false);
      expect(isVisiblyBusy(s), state).toBe(busy);
    }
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

describe("applyReducedState / workflow runs", () => {
  it("restores a run launched before the replay window and follows its task", () => {
    const agent = {
      agentId: "d1",
      toolCallId: "toolu_wf",
      workflow: { run_id: "wf_1", name: "drafts", phase: "Draft" },
      description: "d1",
      prompt: "",
      model: "",
      status: "completed" as const,
      startedAt: "2026-10-30T10:00:00Z",
      endedAt: "2026-10-30T10:00:10Z",
      toolCount: 0,
      tools: [],
      lastTool: null,
      lastText: null,
      result: null,
      warning: null,
    };
    // Only the snapshot knows the launch; its first phase is done.
    let state = applyReducedState(
      { ...emptyAcpState(), backgroundAgents: [agent] },
      reducedState({
        background_tasks: [{ task_id: "wfx", command: "drafts", status: "running", workflow: true }],
        workflow_runs: [{ task_id: "wfx", tool_call_id: "toolu_wf", name: "drafts" }],
      }),
    );
    const live = () => workflowRunning(state.workflowRuns.toolu_wf, state.backgroundTasks, state.backgroundAgents);
    expect(state.workflowRuns.toolu_wf).toMatchObject({ taskId: "wfx", name: "drafts" });
    expect(shellTasks(state.backgroundTasks)).toEqual([]);
    expect(live()).toBe(true);
    state = ev(state, 1, { BackgroundTaskFinished: { task_id: "wfx", ended_at: "2026-10-30T10:01:00Z" } });
    expect(live()).toBe(false);
    expect(state.workflowRuns.toolu_wf).toMatchObject({ endedAt: "2026-10-30T10:01:00Z" });
  });
});

describe("transcriptRowToActivity (Tier 4 wire mapping)", () => {
  it("carries the sending plugin of a user prompt and omits it otherwise", () => {
    const base = { id: "u-1", group_id: "g-1", kind: "user_prompt" as const, at: "2026-01-01T00:00:00Z", text: "hi" };
    expect(transcriptRowToActivity({ ...base, origin_plugin: "cron" }, "s-1").originPlugin).toBe("cron");
    expect("originPlugin" in transcriptRowToActivity(base, "s-1")).toBe(false);
    expect(transcriptRowToActivity({ ...base, origin_session: "s-2" }, "s-1").originSession).toBe("s-2");
    expect("originSession" in transcriptRowToActivity(base, "s-1")).toBe(false);
  });
});

describe("mergeServerRows (Tier 4 reconcile-by-id)", () => {
  const start = (id: string, over: Partial<ToolCall> = {}) => ({
    id: `start-${id}`,
    kind: "tool_start" as const,
    text: "Bash",
    toolCallId: id,
    at: "2026-01-01T00:00:00Z",
    tool: tc(id, over),
  });

  it("merges a sparse synth tool_start into a richer existing start at the seam (#2711)", () => {
    const existing = [start("a", { kind: "execute", args_preview: '{"x":1}' })];
    const sparse = {
      id: "start-a",
      kind: "tool_start" as const,
      text: "tool call",
      toolCallId: "a",
      at: "2026-01-01T00:00:00Z",
      tool: tc("a", { kind: "other", args_preview: "" }),
    };
    const merged = mergeServerRows(existing, [sparse]);
    expect(merged).toHaveLength(1);
    expect(merged[0]!.tool?.kind).toBe("execute");
    expect(merged[0]!.tool?.args_preview).toBe('{"x":1}');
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
    state = applyReducedState(
      { ...state, lastErrorEvidence: null },
      reducedState({ operation_error: evidence, turn_active: false }),
      [],
      2,
    );
    expect(state.lastError).toBe("request failed");
    expect(state.lastErrorEvidence).toEqual(evidence);
    expect(applyReducedState(state, reducedState({ turn_active: false }), [], 1).lastErrorEvidence).toEqual(evidence);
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
    expect(applyReducedState(state, reducedState({ operation_error: evidence }), [], 2).lastErrorEvidence).toBeNull();
  });

  it("fences late progress after a failed prompt outside the replay window", () => {
    let state = applyReducedState(emptyAcpState(), reducedState({ prompt_failed: true }), [], 10);
    state = ev(state, 9, { UserPromptSent: { text: "replayed original prompt" } });
    expect(state.turnActive).toBe(false);
    state = ev(state, 11, { AgentThoughtChunk: { text: "late output" } });
    expect(state.turnActive).toBe(false);
    state = ev(state, 12, { UserPromptSent: { text: "explicit follow-up" } });
    state = applyReducedState(state, reducedState({ prompt_failed: true, turn_active: false }), [], 10);
    state = ev(state, 13, { AgentThoughtChunk: { text: "new output" } });
    expect(state.turnActive).toBe(true);
  });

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
