import { describe, expect, it } from "vitest";

import { reducer as acpHookReducer } from "../hooks/useAcpSession";
import {
  applyEvent,
  applyReducedState,
  emptyAcpState,
  isVisiblyBusy,
  MAX_FINISHED_BACKGROUND_TASKS,
  normaliseTurnState,
  type AcpEvent,
  type AcpState,
  canDecideRequest,
  nativeInputAvailable,
  revokeNativeAuthority,
  type BackgroundAgentWire,
  type ReducedState,
  type SubagentRecord,
} from "./acpTypes";

const ev = (state: AcpState, seq: number, event: AcpEvent) => applyEvent(state, { session_id: "s-1", seq, event });
const fold = (state: AcpState, ...events: AcpEvent[]) => events.reduce((s, e) => ev(s, s.lastSeq + 1, e), state);

const prompt = (text = "hi", prompt_id?: string): AcpEvent => ({
  UserPromptSent: prompt_id ? { text, prompt_id } : { text },
});
const stopped = (reason: string): AcpEvent => ({ Stopped: { reason } });
const usage = (used: number, cost?: number, size = 200_000): AcpEvent => ({
  UsageUpdated: {
    usage: cost === undefined ? { used, size } : { used, size, cost: { amount: cost, currency: "USD" } },
  },
});
const reset = (reason = "session/load failed"): AcpEvent => ({
  SessionContextReset: { reason },
});
const assigned: AcpEvent = { AcpSessionAssigned: { acp_session_id: "fresh" } };
const diffComments: AcpEvent = {
  UserDiffCommentsPrompt: {
    intro: "a",
    outro: "b",
    isMultiRepo: true,
    comments: [],
    assembledMarkdown: "a\n",
  },
};
const incompatibleDetail = {
  kind: "incompatible_agent_version" as const,
  package_name: "@agentclientprotocol/claude-agent-acp",
  installed: "0.32.0",
  required: "0.39.0",
  install_command: "npm install -g @agentclientprotocol/claude-agent-acp@latest",
  auto_install: false,
};
const toolStart: AcpEvent = {
  ToolCallStarted: {
    tool_call: {
      id: "tc-1",
      name: "Read File",
      kind: "read",
      args_preview: "{}",
      started_at: "2026-01-01T00:00:00Z",
    },
  },
};
const future = new Date(Date.now() + 95_000).toISOString();
const past = new Date(Date.now() - 5_000).toISOString();

describe("applyEvent control state", () => {
  it("drops a frame at or below lastSeq", () => {
    const seeded: AcpState = { ...emptyAcpState(), lastSeq: 3 };
    expect(ev(seeded, 3, prompt())).toBe(seeded);
  });

  it.each(["plain", "diff comments"])("a %s prompt applies the per-turn resets", (kind) => {
    const stale: AcpState = {
      ...emptyAcpState(),
      startupError: "old",
      lastError: "old",
      workerStopped: true,
      workerRestarting: true,
      workerIdleStopped: true,
      agentUnresponsive: true,
      agentOrphaned: true,
      contextPrimerAvailable: { resetSeq: 1, reason: "x" },
      monitorArmed: true,
      monitorDescription: "watch",
    };
    expect(fold(stale, kind === "plain" ? prompt() : diffComments)).toMatchObject({
      startupError: null,
      lastError: null,
      workerStopped: false,
      workerRestarting: false,
      workerIdleStopped: false,
      agentUnresponsive: false,
      agentOrphaned: false,
      contextPrimerAvailable: null,
      monitorArmed: false,
      monitorDescription: null,
      turnActive: true,
    });
  });

  const transitions: [string, AcpEvent[], Partial<AcpState>][] = [
    ["AcpSessionAssigned touches no conversation state", [assigned], { lastSeq: 1, activity: [], sessionUsage: null }],
    ["user_stopped closes the turn", [prompt(), stopped("user_stopped")], { workerStopped: true, turnActive: false }],
    [
      "force-end closes the unassigned turn without ending the start",
      [prompt(), stopped("user_forced")],
      { turnActive: false, serverTurnActive: false, restartEpoch: 0 },
    ],
    ["prompt_complete is not a worker stop", [prompt(), stopped("prompt_complete")], { workerStopped: false }],
    [
      "a spurious Stopped does not poison the next prompt",
      [prompt(), stopped("x"), stopped("x"), prompt()],
      { turnActive: true, promptSeq: 2 },
    ],
    [
      "user_stopped then restart_pending",
      [stopped("user_stopped"), stopped("restart_pending")],
      { workerStopped: false, workerRestarting: true },
    ],
    [
      "idle_auto_stop",
      [stopped("idle_auto_stop")],
      {
        workerIdleStopped: true,
        workerStopped: false,
        workerRestarting: false,
        turnActive: false,
      },
    ],
    [
      "prompt_orphaned",
      [prompt(), stopped("prompt_orphaned")],
      {
        agentOrphaned: true,
        workerRestarting: true,
        workerStopped: false,
        agentUnresponsive: false,
      },
    ],
    [
      "agent_unresponsive then prompt_orphaned",
      [stopped("agent_unresponsive"), stopped("prompt_orphaned")],
      { agentUnresponsive: false, agentOrphaned: true },
    ],
    [
      "prompt_orphaned then agent_unresponsive",
      [stopped("prompt_orphaned"), stopped("agent_unresponsive")],
      { agentOrphaned: false, agentUnresponsive: true, workerRestarting: true },
    ],
    [
      "prompt_orphaned then user_stopped",
      [stopped("prompt_orphaned"), stopped("user_stopped")],
      { agentOrphaned: false },
    ],
    [
      "prompt_orphaned then restart_pending",
      [stopped("prompt_orphaned"), stopped("restart_pending")],
      { agentOrphaned: false, workerRestarting: true },
    ],
    ...["user_stopped", "restart_pending", "idle_auto_stop", "prompt_orphaned"].map(
      (reason): [string, AcpEvent[], Partial<AcpState>] => [
        `Raw AcpSessionAssigned cannot heal the ${reason} banner`,
        [stopped(reason), assigned],
        {
          workerStopped: reason === "user_stopped",
          workerRestarting: reason === "restart_pending" || reason === "prompt_orphaned",
          workerIdleStopped: reason === "idle_auto_stop",
          agentOrphaned: reason === "prompt_orphaned",
          connectionReady: false,
        },
      ],
    ),
    [
      "IncompatibleAgent",
      [{ IncompatibleAgent: { detail: incompatibleDetail } }],
      { incompatibleAgent: incompatibleDetail },
    ],
    [
      "Raw AcpSessionAssigned cannot heal a compatibility diagnostic",
      [{ IncompatibleAgent: { detail: incompatibleDetail } }, assigned],
      { incompatibleAgent: incompatibleDetail, connectionReady: false },
    ],
    [
      "AgentStartupError closes the turn",
      [prompt(), { AgentStartupError: { message: "boom" } }],
      { turnActive: false, startupError: "boom", startupCause: null },
    ],
    [
      "AgentStartupError keeps its machine-readable cause",
      [{ AgentStartupError: { message: "login", cause: { kind: "sandbox_login_required" } } }],
      { startupError: "login", startupCause: { kind: "sandbox_login_required" } },
    ],
    [
      "an unsupported sandbox login cause is kept as it came",
      [{ AgentStartupError: { message: "no", cause: { kind: "sandbox_login_unsupported" } } }],
      { startupError: "no", startupCause: { kind: "sandbox_login_unsupported" } },
    ],
    [
      "a container_missing cause is kept as it came",
      [{ AgentStartupError: { message: "gone", cause: { kind: "container_missing" } } }],
      { startupError: "gone", startupCause: { kind: "container_missing" } },
    ],
    [
      "AgentStartupError keeps the command and profile its recovery needs",
      [
        {
          AgentStartupError: {
            message: "login",
            cause: { kind: "sandbox_login_required", command: "claude", profile: "work" },
          },
        },
      ],
      {
        startupError: "login",
        startupCause: { kind: "sandbox_login_required", command: "claude", profile: "work" },
      },
    ],
    [
      "an AgentStartupError without a cause drops the previous one",
      [
        {
          AgentStartupError: {
            message: "login",
            cause: { kind: "sandbox_login_required", command: "claude", profile: "work" },
          },
        },
        { AgentStartupError: { message: "boom" } },
      ],
      { startupError: "boom", startupCause: null },
    ],
    [
      "a new prompt clears the startup cause",
      [
        {
          AgentStartupError: {
            message: "login",
            cause: { kind: "sandbox_login_required", command: "claude", profile: "work" },
          },
        },
        prompt(),
      ],
      { startupError: null, startupCause: null },
    ],
    [
      "IntegrationLost closes the turn",
      [prompt(), { IntegrationLost: { reason: { kind: "contract_violation", detail: "bad key" } } }],
      {
        turnActive: false,
        integrationLost: { kind: "contract_violation", detail: "bad key" },
      },
    ],
    [
      "a reset after a prompt arms the primer",
      [usage(100), prompt(), reset("bad id")],
      {
        sessionUsage: null,
        contextPrimerAvailable: { resetSeq: 3, reason: "bad id" },
      },
    ],
    [
      "an empty reset reason gets a fallback",
      [prompt(), reset("")],
      {
        contextPrimerAvailable: {
          resetSeq: 2,
          reason: expect.stringMatching(/\S/),
        },
      },
    ],
    [
      "a reset before any prompt stays silent",
      [usage(100), reset()],
      { sessionUsage: null, contextPrimerAvailable: null, lastSeq: 2 },
    ],
    [
      "ConversationCompacted drops usage without arming the primer",
      [usage(100), "ConversationCompacted"],
      { activity: [], sessionUsage: null, contextPrimerAvailable: null },
    ],
    [
      "a mid-wait prompt keeps the pending wakeup",
      [{ WakeupScheduled: { at: future, reason: "wake" } }, prompt()],
      { nextWakeupAt: future, nextWakeupReason: "wake" },
    ],
    [
      "a prompt after the wake time clears it",
      [{ WakeupScheduled: { at: past, reason: "wake" } }, prompt()],
      { nextWakeupAt: null, nextWakeupReason: null },
    ],
    [
      "MonitorArmed",
      [{ MonitorArmed: { description: "clippy passes" } }],
      { monitorArmed: true, monitorDescription: "clippy passes" },
    ],
    [
      "a monitor persists through agent activity",
      [{ MonitorArmed: { description: "b" } }, "ThinkingStarted", { AgentMessageChunk: { text: "x" } }],
      { monitorArmed: true },
    ],
    [
      "a monitor persists past the arming turn's Stopped",
      [{ MonitorArmed: { description: "w" } }, stopped("prompt_complete")],
      { monitorArmed: true },
    ],
    ...["prompt_complete", "agent_idle"].map((reason): [string, AcpEvent[], Partial<AcpState>] => [
      `a fired monitor clears when the turn ends with ${reason}`,
      [{ MonitorArmed: { description: "w" } }, toolStart, stopped(reason)],
      { monitorArmed: false, monitorDescription: null },
    ]),
    [
      "ModeSwitchFailed",
      [
        {
          ModeSwitchFailed: { mode_id: "bypassPermissions", reason: "denied" },
        },
      ],
      {
        modeSwitchFailed: expect.objectContaining({
          modeId: "bypassPermissions",
          reason: "denied",
        }),
      },
    ],
    [
      "CurrentModeChanged clears a mode switch failure",
      [{ ModeSwitchFailed: { mode_id: "b", reason: "d" } }, { CurrentModeChanged: { current_mode_id: "acceptEdits" } }],
      { modeSwitchFailed: null },
    ],
  ];

  it.each(transitions)("%s", (_name, events, expected) => {
    expect(fold(emptyAcpState(), ...events)).toMatchObject(expected);
  });

  it("adopts and clears integration loss only from a current, explicit daemon projection", () => {
    const reduced = (extra: Partial<ReducedState> = {}): ReducedState => ({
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
      ...extra,
    });

    const loss = reduced({ integration_lost: { kind: "proxy_exited" } });
    expect(applyReducedState(emptyAcpState(), loss).integrationLost).toBeNull();
    expect(applyReducedState(emptyAcpState(), loss, [], 1).integrationLost).toEqual({ kind: "proxy_exited" });

    const live = applyEvent(emptyAcpState(), {
      session_id: "s-1",
      seq: 1,
      event: { IntegrationLost: { reason: { kind: "hold_overflow" } } },
    });
    expect(live.integrationLost).toEqual({ kind: "hold_overflow" });
    const noLoss = reduced({ integration_lost: null });
    expect(applyReducedState(live, noLoss, [], 0).integrationLost).toEqual({ kind: "hold_overflow" });
    const omitted = applyReducedState(live, reduced(), [], 2);
    expect(omitted.integrationLost).toEqual({ kind: "hold_overflow" });
    expect(applyReducedState(omitted, noLoss, [], 3).integrationLost).toBeNull();
  });
  it("reads a snapshot elicitation without a mode as a form", () => {
    const legacy = { nonce: "e-old", message: "Pick", questions: [], resolved: null };
    const reduced = { pending_approvals: [], pending_elicitations: [legacy] } as unknown as ReducedState;
    expect(applyReducedState(emptyAcpState(), reduced).pendingElicitations).toEqual([{ ...legacy, mode: "form" }]);
  });
});

const reduced = (turn_active: boolean): ReducedState => ({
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
  turn_active,
  cancelling: false,
  compacting: false,
});

describe("turnActive: daemon truth plus an optimistic overlay (#3417)", () => {
  it("force-end after current Native readiness closes the turn and ends the restart", () => {
    const ready = applyReducedState(emptyAcpState(), { ...reduced(true), connection_ready: true }, [], 2);
    const restarting = { ...ready, restartInFlight: true };
    expect(ev(restarting, 3, stopped("user_forced"))).toMatchObject({
      turnActive: false,
      serverTurnActive: false,
      restartInFlight: false,
      restartEpoch: restarting.restartEpoch + 1,
    });
  });

  it("authorizes only canonical Original nonces before Applied and revokes them on snapshot or disconnect", () => {
    const snapshot = { ...reduced(false), original_decision_nonces: ["original"] };
    const live = applyReducedState(emptyAcpState(), snapshot, [], 10);
    expect(canDecideRequest(live, "original")).toBe(true);
    expect(canDecideRequest(live, "historical")).toBe(false);
    expect(nativeInputAvailable(live)).toBe(false);
    expect(canDecideRequest(applyReducedState(live, reduced(false), [], 11), "original")).toBe(false);
    expect(canDecideRequest(revokeNativeAuthority(live), "original")).toBe(false);
    expect(canDecideRequest(normaliseTurnState(live), "original")).toBe(false);
    expect(canDecideRequest(applyReducedState(emptyAcpState(), snapshot), "original")).toBe(false);
    const current = applyReducedState(live, { ...reduced(false), connection_ready: true }, [], 11);
    expect(nativeInputAvailable(current)).toBe(true);
    expect(canDecideRequest(current, "current")).toBe(true);
  });
  const steering: AcpEvent = {
    PromptCapabilities: {
      image: false,
      audio: false,
      embedded_context: false,
      steering: true,
    },
  };

  describe("workflow runs from _meta.aoe", () => {
    const started = (run_id: string): AcpEvent => ({ WorkflowRunStarted: { run_id } });
    const progress = (run_id: string, completed: number, label = "step"): AcpEvent => ({
      WorkflowRunProgress: { run_id, progress: { label, completed, total: 3 } },
    });
    const finished = (run_id: string): AcpEvent => ({ WorkflowRunFinished: { run_id, status: "failed" } });
    const ids = (s: AcpState) => s.lifecycleRuns.map((r) => r.runId);
    const openIds = (s: AcpState) => s.lifecycleRuns.filter((r) => !r.finished).map((r) => r.runId);

    it("tracks start, progress and finish, and a repeated start keeps the progress", () => {
      let s = fold(emptyAcpState(), started("a"), progress("a", 1), started("a"), started("b"));
      expect(ids(s)).toEqual(["a", "b"]);
      expect(s.lifecycleRuns[0]!.progress).toEqual({ label: "step", completed: 1, total: 3 });
      expect(isVisiblyBusy(s)).toBe(true);

      s = fold(s, progress("a", 2), progress("c", 1));
      expect(s.lifecycleRuns[0]!.progress?.completed).toBe(2);
      expect(ids(s)).toEqual(["a", "b", "c"]);

      s = fold(s, finished("a"), finished("zzz"), progress("a", 3));
      expect(openIds(s)).toEqual(["b", "c"]);
      expect(s.lifecycleRuns.find((r) => r.runId === "a")).toMatchObject({
        finished: true,
        status: "failed",
        progress: { completed: 2 },
      });
      expect(isVisiblyBusy(fold(s, finished("b"), finished("c")))).toBe(false);

      // A reused run id replaces its finished row.
      s = fold(s, started("a"));
      expect(ids(s)).toEqual(["b", "c", "a"]);
      expect(openIds(s)).toEqual(["b", "c", "a"]);
    });

    it("keeps the latest finish after 20 later-started runs, without evicting open runs", () => {
      let s = fold(emptyAcpState(), started("a"), progress("a", 1), started("open-first"));
      for (let i = 1; i <= MAX_FINISHED_BACKGROUND_TASKS; i++) {
        s = fold(s, started(`b${i}`), finished(`b${i}`));
      }
      s = fold(s, started("open-second"), finished("a"));
      expect(s.lifecycleRuns).toHaveLength(MAX_FINISHED_BACKGROUND_TASKS + 2);
      expect(openIds(s)).toEqual(["open-first", "open-second"]);
      expect(ids(s)).not.toContain("b1");
      expect(s.lifecycleRuns[1]!.runId).toBe("b2");
      expect(s.lifecycleRuns.at(-1)).toMatchObject({
        runId: "a",
        finished: true,
        status: "failed",
        progress: { label: "step", completed: 1, total: 3 },
      });
      const before = s.lifecycleRuns;
      s = fold(s, finished("unknown"), { WorkflowRunFinished: { run_id: "b2", status: "completed" } });
      expect(s.lifecycleRuns).toEqual(before);
    });

    it.each(["failed", "completed", "stopped", "killed", undefined] as const)(
      "keeps first producer outcome %s after inference, including after a snapshot",
      (status) => {
        const end = (inferred: boolean, outcome: BackgroundTaskStatus | undefined): AcpEvent => ({
          WorkflowRunFinished: { run_id: "a", inferred, status: outcome },
        });
        for (const inferred of [true, false]) {
          const prefix = fold(emptyAcpState(), started("a"), started("b"), end(inferred, "stopped"), started("c"));
          const snapshot: ReducedState = {
            ...reduced(false),
            lifecycle_runs: [
              { run_id: "b" },
              { run_id: "a", finished: true, status: "stopped", ...(inferred && { inferred: true }) },
              { run_id: "c" },
            ],
          };
          const full = fold(prefix, end(false, status));
          const cold = fold(applyReducedState(emptyAcpState(), snapshot), end(false, status));
          expect(cold.lifecycleRuns).toEqual(full.lifecycleRuns);
          expect(ids(full)).toEqual(["b", "a", "c"]);
          expect(full.lifecycleRuns[1]).toMatchObject({
            finished: true,
            status: inferred ? (status ?? null) : "stopped",
          });
          expect(full.lifecycleRuns[1]?.inferred).toBeFalsy();
          expect(fold(full, end(false, "failed"), end(true, "stopped")).lifecycleRuns).toEqual(full.lifecycleRuns);
        }
      },
    );

    it("caps inferred finishes and preserves open runs when A finishes last", () => {
      const end = (run_id: string): AcpEvent => ({
        WorkflowRunFinished: { run_id, status: "stopped", inferred: true },
      });
      let s = fold(emptyAcpState(), started("a"), started("open-first"));
      for (let i = 1; i <= MAX_FINISHED_BACKGROUND_TASKS; i++) s = fold(s, started(`b${i}`), end(`b${i}`));
      s = fold(s, started("open-second"), end("a"));
      expect(s.lifecycleRuns).toHaveLength(MAX_FINISHED_BACKGROUND_TASKS + 2);
      expect(openIds(s)).toEqual(["open-first", "open-second"]);
      expect(ids(s)).not.toContain("b1");
      expect(s.lifecycleRuns.at(-1)).toMatchObject({ runId: "a", inferred: true });
      expect(fold(s, finished("a")).lifecycleRuns.at(-1)).toMatchObject({ runId: "a", status: "failed" });
    });
  });

  it("N prompts steered into one turn are all closed by its single Stopped", () => {
    let state = fold(emptyAcpState(), steering);
    state = applyReducedState(state, { ...reduced(false), connection_ready: true }, [], state.lastSeq);
    for (const id of ["p1", "p2", "p3", "p4", "p5"]) {
      state = acpHookReducer(state, { kind: "user_prompt", id, text: id });
      expect(state.turnActive).toBe(true);
      state = fold(state, prompt(id, id));
      state = applyReducedState(state, { ...reduced(true), connection_ready: true }, [], state.lastSeq);
      expect(state.turnActive).toBe(true);
    }
    expect(state).toMatchObject({ inflightPromptIds: [], promptSeq: 5 });
    state = fold(state, stopped("prompt_complete"));
    state = applyReducedState(state, { ...reduced(false), connection_ready: true }, [], state.lastSeq);
    expect(state).toMatchObject({ turnActive: false, serverTurnActive: false });
  });

  it("a late Stopped from a prior turn does not clobber a fresh follow-up", () => {
    let state = fold(emptyAcpState(), prompt("first"));
    state = acpHookReducer(state, {
      kind: "user_prompt",
      id: "cmp-fu",
      text: "follow-up",
    });
    state = fold(state, stopped("prompt_complete"));
    expect(state).toMatchObject({ serverTurnActive: false, turnActive: true });
    expect(applyReducedState(state, reduced(false)).turnActive).toBe(true);
    state = fold(state, prompt("follow-up", "cmp-fu"));
    expect(state).toMatchObject({
      inflightPromptIds: [],
      turnActive: true,
      promptSeq: 2,
    });
    expect(fold(state, stopped("prompt_complete")).turnActive).toBe(false);
  });
});

describe("normaliseTurnState (persisted-state backfill)", () => {
  const persisted = (over: Partial<AcpState>, ...omit: (keyof AcpState)[]) => {
    const state: Partial<AcpState> = { ...emptyAcpState(), ...over };
    for (const key of omit) delete state[key];
    return state as AcpState;
  };
  const prompts = [
    { id: "a", kind: "user_prompt" as const, text: "one", at: "" },
    { id: "b", kind: "message" as const, text: "hi", at: "" },
    { id: "c", kind: "user_prompt" as const, text: "two", at: "" },
  ];

  it.each<[string, AcpState, Partial<AcpState>]>([
    [
      "seeds serverTurnActive from turnActive",
      persisted({ turnActive: true }, "serverTurnActive"),
      { serverTurnActive: true, turnActive: true },
    ],
    [
      "seeds an idle serverTurnActive",
      persisted({ turnActive: false }, "serverTurnActive"),
      { serverTurnActive: false, turnActive: false },
    ],
    [
      "never restores in-flight prompt ids",
      persisted({ turnActive: true, inflightPromptIds: ["cmp-stale"] }),
      { inflightPromptIds: [], turnActive: false },
    ],
    ["counts prompt rows into promptSeq", persisted({ activity: prompts }, "promptSeq"), { promptSeq: 2 }],
    [
      "backfills compactionReminderDismissed",
      persisted({}, "compactionReminderDismissed"),
      { compactionReminderDismissed: null },
    ],
    ["backfills agentOrphaned", persisted({}, "agentOrphaned"), { agentOrphaned: false }],
    ["backfills usageBaseline", persisted({}, "usageBaseline"), { usageBaseline: null }],
    ["keeps a usageBaseline", persisted({ usageBaseline: { cost: 0.42 } }), { usageBaseline: { cost: 0.42 } }],
  ])("%s", (_name, state, expected) => {
    expect(normaliseTurnState(state)).toMatchObject(expected);
  });
});

describe("a refused launch answered after a recovery event", () => {
  const apply = (state: AcpState, event: AcpEvent) => ev(state, 1, event);
  const sent = (state: AcpState) => acpHookReducer(state, { kind: "user_prompt", id: "p-1", text: "hi" });
  const refused = (state: AcpState) =>
    acpHookReducer(state, {
      kind: "blocked_launch",
      message: "sandbox login required",
      cause: { kind: "sandbox_login_required" },
      promptId: "p-1",
    });

  it("sets the login cause when nothing recovered meanwhile", () => {
    expect(refused(sent(emptyAcpState())).startupCause).toEqual({ kind: "sandbox_login_required" });
  });

  it("ignores a refused launch after a new prompt starts", () => {
    const state = refused(apply(sent(emptyAcpState()), prompt()));
    expect(state).toMatchObject({ startupCause: null, startupError: null });
  });

  it("does not treat a historical session assignment as recovery", () => {
    const assignedState = apply(sent(emptyAcpState()), assigned);
    expect(nativeInputAvailable(assignedState)).toBe(false);
    expect(refused(assignedState).startupCause).toEqual({ kind: "sandbox_login_required" });
  });

  it("keeps guidance when replay catches up an older prompt", () => {
    const cold = applyReducedState(emptyAcpState(), reduced(false), [], 2);
    expect(refused(apply(sent(cold), prompt())).startupCause).toEqual({ kind: "sandbox_login_required" });
  });

  it("gives a current ready snapshot priority over launch failures and covered replay", () => {
    const ready = { ...reduced(false), connection_ready: true };
    const starting = sent(emptyAcpState());
    const recovered = applyReducedState(starting, ready, [], 2);
    expect(nativeInputAvailable(recovered)).toBe(true);
    expect(refused(recovered)).toMatchObject({ startupCause: null, startupError: null });
    expect(applyReducedState(refused(starting), ready, [], 2)).toMatchObject({
      startupCause: null,
      startupError: null,
    });
    expect(
      apply(recovered, {
        AgentStartupError: { message: "login", cause: { kind: "sandbox_login_required" } },
      }),
    ).toMatchObject({ startupCause: null, startupError: null });
    expect(refused(sent(recovered)).startupCause).toEqual({ kind: "sandbox_login_required" });
  });
});

describe("background agents from reduced_state (#6787)", () => {
  const wire = (agent_id: string, over: Partial<BackgroundAgentWire> = {}): BackgroundAgentWire => ({
    agent_id,
    tool_call_id: `tool-${agent_id}`,
    description: "inspect",
    prompt: "p",
    model: "m",
    status: "running",
    started_at: "2026-01-01T00:00:00Z",
    ...over,
  });
  const snapshot = (background_agents?: BackgroundAgentWire[], subagents?: SubagentRecord[]) =>
    ({
      agent: "claude",
      model: null,
      mode: "default",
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
      background_agents,
      subagents,
    }) as unknown as ReducedState;
  const launched = (id: string): AcpEvent => ({
    BackgroundAgentLaunched: {
      agent_id: id,
      tool_call_id: `tool-${id}`,
      description: "inspect",
      prompt: "p",
      model: "m",
      started_at: "2026-01-01T00:00:00Z",
    },
  });

  it("adopts the daemon list as the authority, dropping records it capped away", () => {
    const held = fold(emptyAcpState(), launched("old"), launched("kept"));
    const next = applyReducedState(
      held,
      snapshot([wire("kept", { status: "completed", ended_at: "t", tool_count: 2 })]),
    );
    expect(next.backgroundAgents).toEqual([
      expect.objectContaining({
        agentId: "kept",
        status: "completed",
        endedAt: "t",
        toolCount: 2,
        tools: [],
        lastTool: null,
        result: null,
        warning: null,
        workflow: null,
      }),
    ]);
  });
});

describe("context-window latch (upstream claude-agent-acp #596)", () => {
  const modelIs = (current_value: string): AcpEvent => ({
    ConfigOptionsUpdated: {
      options: [
        {
          id: "model",
          name: "Model",
          category: "model",
          current_value,
          options: [],
        },
      ],
    },
  });

  it("keeps the largest window through a 200k downgrade", () => {
    const state = fold(emptyAcpState(), usage(10_000, undefined, 200_000), usage(20_000, undefined, 1_000_000));
    expect(fold(state, usage(30_000, undefined, 200_000)).sessionUsage).toMatchObject({
      size: 1_000_000,
      used: 30_000,
    });
  });

  it.each<[string, AcpEvent[]]>([
    ["a context boundary", ["SessionCleared"]],
    ["a model change", [modelIs("haiku")]],
  ])("resets on %s", (_name, boundary) => {
    let state = fold(emptyAcpState(), modelIs("sonnet"), usage(20_000, undefined, 1_000_000), ...boundary);
    expect(state.sessionUsage).toBeNull();
    state = fold(state, usage(5_000, undefined, 200_000));
    expect(state.sessionUsage?.size).toBe(200_000);
  });
});
