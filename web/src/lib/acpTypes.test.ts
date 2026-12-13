import { describe, expect, it } from "vitest";

import { reducer as acpHookReducer } from "../hooks/useAcpSession";
import {
  applyEvent,
  applyReducedState,
  deriveTurnActive,
  emptyAcpState,
  hasActiveBackgroundAgent,
  isVisiblyBusy,
  normaliseTurnState,
  visibleSessionNotices,
  type AcpEvent,
  type AcpState,
  type BackgroundAgent,
  type BackgroundAgentWire,
  type ConfigOptionDescriptor,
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
const switched: AcpEvent = {
  AgentSwitched: { from: "claude", to: "codex", reason: "rate_limited" },
};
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
  it.each(["plain", "diff comments"])("a %s prompt opens the turn without adding a row", (kind) => {
    const next = fold(emptyAcpState(), kind === "plain" ? prompt() : diffComments);
    expect(next).toMatchObject({
      activity: [],
      serverTurnActive: true,
      turnActive: true,
      promptSeq: 1,
      lastSeq: 1,
    });
  });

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
      rateLimitRetriesExhausted: true,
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
      rateLimitRetriesExhausted: false,
      contextPrimerAvailable: null,
      monitorArmed: false,
      monitorDescription: null,
      turnActive: true,
    });
  });

  const transitions: [string, AcpEvent[], Partial<AcpState>][] = [
    ["AcpSessionAssigned touches no conversation state", [assigned], { lastSeq: 1, activity: [], sessionUsage: null }],
    ["user_stopped closes the turn", [prompt(), stopped("user_stopped")], { workerStopped: true, turnActive: false }],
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
    ["rate_limit_exhausted_retries", [stopped("rate_limit_exhausted_retries")], { rateLimitRetriesExhausted: true }],
    [
      "RateLimitAutoResumed ends the exhausted park",
      [stopped("rate_limit_exhausted_retries"), { RateLimitAutoResumed: { resets_at: future } }],
      { rateLimitRetriesExhausted: false },
    ],
    [
      "AgentSwitched ends the exhausted park",
      [stopped("rate_limit_exhausted_retries"), switched],
      { rateLimitRetriesExhausted: false },
    ],
    // The armed park: the composer treats a worker-down 503 as re-queueable
    // wherever the daemon would have sent, so this flag has to track the park
    // the daemon actually sends into, not only the cap.
    ["rate_limited", [stopped("rate_limited")], { rateLimitParked: true, rateLimitRetriesExhausted: false }],
    ["a prompt landing ends the armed park", [stopped("rate_limited"), prompt()], { rateLimitParked: false }],
    [
      "an auto-resume attempt does not end the armed park, matching the daemon",
      [stopped("rate_limited"), { RateLimitAutoResumed: { resets_at: future } }],
      { rateLimitParked: true },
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
        `AcpSessionAssigned clears the ${reason} banner`,
        [stopped(reason), assigned],
        {
          workerStopped: false,
          workerRestarting: false,
          workerIdleStopped: false,
          agentOrphaned: false,
        },
      ],
    ),
    [
      "IncompatibleAgent",
      [{ IncompatibleAgent: { detail: incompatibleDetail } }],
      { incompatibleAgent: incompatibleDetail },
    ],
    [
      "AcpSessionAssigned heals IncompatibleAgent",
      [{ IncompatibleAgent: { detail: incompatibleDetail } }, assigned],
      { incompatibleAgent: null },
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
      "IntegrationLost closes the turn and surfaces the reason",
      [prompt(), { IntegrationLost: { reason: { kind: "contract_violation", detail: "bad key" } } }],
      {
        turnActive: false,
        startupError: null,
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

  // #4242: advisories are live, so they cap and retire with the turn. The ids
  // must match the daemon's so a later snapshot cannot resurrect a dismissal.
  it("session notices cap at three, are retired by the next turn, and dismiss by id", () => {
    const notice = (title: string, severity = "warning"): AcpEvent => ({
      SessionNotice: { severity, title },
    });

    const one = fold(emptyAcpState(), notice("Model fallback"));
    expect(one.sessionNotices).toEqual([
      {
        id: "notice-1",
        severity: "warning",
        title: "Model fallback",
        description: null,
      },
    ]);

    const many = fold(emptyAcpState(), notice("a"), notice("b"), notice("c"), notice("d"), notice("e"));
    expect(many.sessionNotices.map((n) => n.title)).toEqual(["c", "d", "e"]);

    expect(fold(emptyAcpState(), notice("stale"), prompt("next")).sessionNotices).toEqual([]);

    // A keyed notice (a compaction's failure) is replaced in place by a later error.
    const failed = (description: string): AcpEvent => ({
      SessionNotice: {
        severity: "error",
        title: "Compaction failed",
        description,
        key: "compaction-a",
      },
    });
    const keyed = fold(emptyAcpState(), failed("aborted"), notice("b"), failed("out of tokens"));
    expect(keyed.sessionNotices.map((n) => [n.id, n.description])).toEqual([
      ["notice-compaction-a", "out of tokens"],
      ["notice-2", null],
    ]);

    const dismissed = acpHookReducer(fold(emptyAcpState(), notice("a"), notice("b")), {
      kind: "dismiss_session_notice",
      id: "notice-1",
    });
    expect(visibleSessionNotices(dismissed).map((n) => n.title)).toEqual(["b"]);
    // Re-dismissing is a no-op rather than a duplicate id.
    expect(
      acpHookReducer(dismissed, {
        kind: "dismiss_session_notice",
        id: "notice-1",
      }),
    ).toBe(dismissed);
  });

  // The daemon's list is authoritative, and a replayed frame for a notice the
  // connect snapshot already carried must not show it twice.
  it("adopts session notices from reduced_state without doubling a replayed frame", () => {
    const reduced = (notices?: AcpState["sessionNotices"]): ReducedState =>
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
        ...(notices ? { session_notices: notices } : {}),
      }) as ReducedState;

    const snapshot = [
      {
        id: "notice-7",
        severity: "warning",
        title: "Model fallback",
        description: null,
      },
    ];
    const adopted = applyReducedState(emptyAcpState(), reduced(snapshot));
    expect(adopted.sessionNotices).toEqual(snapshot);

    const replayed = applyEvent(adopted, {
      session_id: "s-1",
      seq: 7,
      event: {
        SessionNotice: { severity: "warning", title: "Model fallback" },
      },
    });
    expect(replayed.sessionNotices).toEqual(snapshot);

    // A daemon without the field must not blow up the picker-style adoption.
    expect(applyReducedState(adopted, reduced()).sessionNotices).toEqual([]);
  });

  it("reads a snapshot elicitation without a mode as a form", () => {
    const legacy = { nonce: "e-old", message: "Pick", questions: [], resolved: null };
    const reduced = { pending_approvals: [], pending_elicitations: [legacy] } as unknown as ReducedState;
    expect(applyReducedState(emptyAcpState(), reduced).pendingElicitations).toEqual([{ ...legacy, mode: "form" }]);
  });

  it("adopts integration_lost from the daemon snapshot and clears a stale live loss", () => {
    const reduced = (extra: object = {}) =>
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
        ...extra,
      }) as ReducedState;

    const adopted = applyReducedState(emptyAcpState(), reduced({ integration_lost: { kind: "proxy_exited" } }));
    expect(adopted.integrationLost).toEqual({ kind: "proxy_exited" });

    const live = applyEvent(emptyAcpState(), {
      session_id: "s-1",
      seq: 1,
      event: { IntegrationLost: { reason: { kind: "hold_overflow" } } },
    });
    expect(live.integrationLost).toEqual({ kind: "hold_overflow" });
    expect(applyReducedState(live, reduced()).integrationLost).toBeNull();
  });

  it("adopts a live child whose last update is older than the replay tail", () => {
    const child = {
      session_id: "child-1",
      parent_session_id: "s-1",
      parent_tool_call_id: null,
      title: null,
      description: null,
      state: "running",
      stop_reason: null,
      cancel_capable: true,
      model: null,
    } as SubagentRecord;
    const base = {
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
      subagents: [child],
    } as unknown as ReducedState;

    const adopted = applyReducedState(emptyAcpState(), base);
    expect(adopted.subagents).toEqual([child]);

    const stopped = { ...child, state: "idle" } as SubagentRecord;
    const replayed = applyEvent(adopted, {
      session_id: "s-1",
      seq: 9,
      event: {
        SubagentUpdated: { subagent: stopped, at: "2026-01-01T00:00:00Z" },
      },
    });
    expect(replayed.subagents).toEqual([{ ...stopped, idle_since: "2026-01-01T00:00:00Z", runs: 1 }]);
    // A snapshot older than the replayed frame must not roll the record back.
    expect(applyReducedState(replayed, base, [], 8).subagents).toEqual(replayed.subagents);
  });

  it("refreshes a stale held subagent from a snapshot at or past lastSeq, keeping local-only children", () => {
    const record = (id: string, state: string, cancel: boolean) =>
      ({
        session_id: id,
        parent_session_id: "s-1",
        parent_tool_call_id: null,
        title: null,
        description: null,
        state,
        stop_reason: null,
        cancel_capable: cancel,
        model: null,
      }) as SubagentRecord;
    const snapshot = (subagents: SubagentRecord[]) =>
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
        subagents,
      }) as unknown as ReducedState;
    const held = applyReducedState(
      emptyAcpState(),
      snapshot([record("a", "running", true), record("local", "running", true)]),
    );
    const stale = { ...held, lastSeq: 7 };

    const next = applyReducedState(stale, snapshot([record("a", "idle", false), record("b", "running", true)]), [], 7);
    expect(next.subagents).toEqual([
      record("a", "idle", false),
      record("local", "running", true),
      record("b", "running", true),
    ]);

    // The idle stamp survives a snapshot that agrees on the state; runs never drop below the held count.
    const stamps = { idle_since: "t2", runs: 2 };
    const stamped = { ...held, lastSeq: 7, subagents: [{ ...record("a", "running", true), ...stamps }] };
    expect(applyReducedState(stamped, snapshot([record("a", "running", true)]), [], 7).subagents[0]).toMatchObject(
      stamps,
    );
    expect(applyReducedState(stamped, snapshot([record("a", "idle", true)]), [], 7).subagents[0]).toEqual({
      ...record("a", "idle", true),
      runs: 2,
    });
    const higher = { ...record("a", "idle", true), runs: 3 };
    expect(applyReducedState(stamped, snapshot([higher]), [], 7).subagents[0]!.runs).toBe(3);
  });

  it("codex /new drops usage to the post-reset baseline (#2979)", () => {
    let state = fold(emptyAcpState(), usage(75_000), prompt("/new"), "SessionCleared", reset("cleared"), assigned);
    expect(state).toMatchObject({ sessionUsage: null, usageBaseline: null });
    state = fold(state, stopped("session_reset"), usage(1_200));
    expect(state.turnActive).toBe(false);
    expect(state.sessionUsage?.used).toBe(1_200);
  });

  it("AgentSwitched records the handoff and clears backend state", () => {
    const seeded: AcpState = {
      ...emptyAcpState(),
      sessionUsage: { used: 100, size: 200_000 },
      usageBaseline: { cost: 4 },
      workerStopped: true,
      workerRestarting: true,
      agentUnresponsive: true,
    };
    expect(fold(seeded, switched)).toMatchObject({
      sessionUsage: null,
      usageBaseline: null,
      workerStopped: false,
      workerRestarting: false,
      agentUnresponsive: false,
      activity: [],
      lastAgentSwitch: { from: "claude", to: "codex", reason: "rate_limited" },
    });
  });
});

describe("cost baseline (#1354)", () => {
  it("SessionCleared adds the current cost to the baseline", () => {
    const seeded: AcpState = {
      ...emptyAcpState(),
      sessionUsage: {
        used: 10,
        size: 200_000,
        cost: { amount: 1.5, currency: "USD" },
      },
      usageBaseline: { cost: 2 },
    };
    expect(fold(seeded, "SessionCleared")).toMatchObject({
      usageBaseline: { cost: 3.5 },
      sessionUsage: null,
    });
  });

  it.each<[string, AcpEvent[], number | null]>([
    ["captured by /clear", [usage(10_000, 0.42), "SessionCleared"], 0.42],
    ["zero for /clear with no prior usage", ["SessionCleared"], 0],
    ["stacked by repeated /clear", [usage(1, 0.1), "SessionCleared", usage(1, 0.15), "SessionCleared"], 0.15],
    ["captured by compaction", [usage(1, 0.3), "ConversationCompacted"], 0.3],
    [
      "stacked by compaction after /clear",
      [usage(1, 0.1), "SessionCleared", usage(1, 0.15), "ConversationCompacted"],
      0.15,
    ],
    ["reset by AgentSwitched", [usage(1, 0.42), "SessionCleared", switched], null],
    ["reset by SessionContextReset", [usage(1, 0.2), "SessionCleared", reset()], null],
  ])("baseline %s", (_name, events, baseline) => {
    const state = fold(emptyAcpState(), ...events);
    if (baseline === null) expect(state.usageBaseline).toBeNull();
    else expect(state.usageBaseline?.cost).toBeCloseTo(baseline, 6);
  });

  it.each<[string, AcpEvent[], number | null]>([
    ["subtracts the baseline", [usage(10_000, 0.42), "SessionCleared", usage(5_000, 0.49)], 0.07],
    ["leaves usage untouched with a zero baseline", ["SessionCleared", usage(1_000, 0.05)], 0.05],
    [
      "uses the accumulated baseline",
      [usage(1, 0.1), "SessionCleared", usage(1, 0.15), "SessionCleared", usage(1, 0.18)],
      0.03,
    ],
    ["subtracts a compaction baseline", [usage(1, 0.3), "ConversationCompacted", usage(1, 0.32)], 0.02],
    [
      "subtracts a stacked baseline",
      [usage(1, 0.1), "SessionCleared", usage(1, 0.15), "ConversationCompacted", usage(1, 0.17)],
      0.02,
    ],
    ["starts a switched backend at zero", [usage(1, 0.42), "SessionCleared", switched, usage(500, 0.01)], 0.01],
    ["passes a costless update through", [usage(1, 0.1), "SessionCleared", usage(1_000)], null],
    [
      "keeps the baseline across a costless update",
      [usage(1, 0.1), "SessionCleared", usage(1_000), usage(1_500, 0.12)],
      0.02,
    ],
    ["clamps a smaller cumulative to zero", [usage(1, 0.5), "SessionCleared", usage(100, 0.1)], 0],
  ])("UsageUpdated %s", (_name, events, cost) => {
    const u = fold(emptyAcpState(), ...events).sessionUsage;
    if (cost === null) expect(u?.cost ?? null).toBeNull();
    else expect(u?.cost?.amount).toBeCloseTo(cost, 6);
  });

  it("keeps the rest of the usage snapshot", () => {
    const u = fold(emptyAcpState(), usage(10_000, 0.42), "SessionCleared", usage(5_000, 0.49)).sessionUsage;
    expect(u).toMatchObject({
      used: 5_000,
      size: 200_000,
      cost: { currency: "USD" },
    });
  });
});

describe("turnActive: daemon truth plus an optimistic overlay (#3417)", () => {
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
  const steering: AcpEvent = {
    PromptCapabilities: {
      image: false,
      audio: false,
      embedded_context: false,
      steering: true,
    },
  };

  it.each([
    [true, [], true],
    [false, [], false],
    [false, ["p1"], true],
    [true, ["p1"], true],
  ])("deriveTurnActive(%s, %o) is %s", (serverTurnActive, inflightPromptIds, expected) => {
    expect(deriveTurnActive({ serverTurnActive, inflightPromptIds })).toBe(expected);
  });

  it("hasActiveBackgroundAgent keys on endedAt, and isVisiblyBusy ORs it with turnActive", () => {
    const bg = (endedAt: string | null): BackgroundAgent => ({
      agentId: "a1",
      toolCallId: "tc1",
      description: "map backend",
      prompt: "do the thing",
      model: "claude-opus-4-8",
      status: endedAt ? "completed" : "running",
      startedAt: "2026-06-27T00:00:00Z",
      endedAt,
      toolCount: 0,
      tools: [],
      lastTool: null,
      lastText: null,
      result: null,
      warning: null,
    });
    const active = [bg(null)];

    expect(
      hasActiveBackgroundAgent({ backgroundAgents: [], backgroundTasks: [], lifecycleRuns: [], subagents: [] }),
    ).toBe(false);
    expect(
      hasActiveBackgroundAgent({
        backgroundAgents: active,
        backgroundTasks: [],
        lifecycleRuns: [],
        subagents: [],
      }),
    ).toBe(true);
    expect(
      hasActiveBackgroundAgent({
        backgroundAgents: [bg("2026-06-27T00:00:10Z")],
        backgroundTasks: [],
        lifecycleRuns: [],
        subagents: [],
      }),
    ).toBe(false);

    expect(
      isVisiblyBusy({
        turnActive: false,
        backgroundAgents: [],
        backgroundTasks: [],
        lifecycleRuns: [],
        subagents: [],
      }),
    ).toBe(false);
    expect(
      isVisiblyBusy({
        turnActive: true,
        backgroundAgents: [],
        backgroundTasks: [],
        lifecycleRuns: [],
        subagents: [],
      }),
    ).toBe(true);
    expect(
      isVisiblyBusy({
        turnActive: false,
        backgroundAgents: active,
        backgroundTasks: [],
        lifecycleRuns: [],
        subagents: [],
      }),
    ).toBe(true);
  });

  it("a background task keeps the session visibly busy until it finishes", () => {
    const started = (task_id: string): AcpEvent => ({
      BackgroundTaskStarted: { task_id, description: "sleep 15" },
    });
    const finished = (task_id: string): AcpEvent => ({
      BackgroundTaskFinished: { task_id },
    });

    const running = fold(emptyAcpState(), started("t1"), started("t2"), started("t1"));
    expect(running.backgroundTasks.map((t) => t.taskId)).toEqual(["t2", "t1"]);
    expect(isVisiblyBusy(running)).toBe(true);

    const oneLeft = fold(running, finished("t1"));
    expect(isVisiblyBusy(oneLeft)).toBe(true);
    const done = fold(oneLeft, finished("t2"));
    expect(done.backgroundTasks.map((t) => t.status)).toEqual(["completed", "completed"]);
    expect(isVisiblyBusy(done)).toBe(false);
  });

  describe("workflow runs from _meta.aoe", () => {
    const started = (run_id: string): AcpEvent => ({ WorkflowRunStarted: { run_id } });
    const progress = (run_id: string, completed: number, label = "step"): AcpEvent => ({
      WorkflowRunProgress: { run_id, progress: { label, completed, total: 3 } },
    });
    const finished = (run_id: string): AcpEvent => ({ WorkflowRunFinished: { run_id } });
    const ids = (s: AcpState) => s.lifecycleRuns.map((r) => r.runId);

    it("tracks start, progress and finish, and a repeated start keeps the progress", () => {
      let s = fold(emptyAcpState(), started("a"), progress("a", 1), started("a"), started("b"));
      expect(ids(s)).toEqual(["a", "b"]);
      expect(s.lifecycleRuns[0]!.progress).toEqual({ label: "step", completed: 1, total: 3 });
      expect(isVisiblyBusy(s)).toBe(true);

      s = fold(s, progress("a", 2), progress("c", 1));
      expect(s.lifecycleRuns[0]!.progress?.completed).toBe(2);
      expect(ids(s)).toEqual(["a", "b", "c"]);

      s = fold(s, finished("a"), finished("zzz"));
      expect(ids(s)).toEqual(["b", "c"]);
      expect(isVisiblyBusy(fold(s, finished("b"), finished("c")))).toBe(false);
    });

    it.each<[string, AcpEvent]>([
      ["SessionContextReset", reset()],
      ["SessionCleared", "SessionCleared"],
    ])("%s clears open runs", (_name, boundary) => {
      expect(fold(emptyAcpState(), started("a"), boundary).lifecycleRuns).toEqual([]);
    });

    it("a snapshot replaces the runs, and omitting the field clears them", () => {
      const base = {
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
      } as ReducedState;
      const local = fold(emptyAcpState(), started("old"));
      const adopted = applyReducedState(local, {
        ...base,
        lifecycle_runs: [{ run_id: "a", progress: { label: "x", completed: 1 } }, { run_id: "b" }],
      });
      expect(adopted.lifecycleRuns).toEqual([
        { runId: "a", progress: { label: "x", completed: 1 } },
        { runId: "b", progress: null },
      ]);
      expect(applyReducedState(adopted, base).lifecycleRuns).toEqual([]);
    });
  });

  it("a generic background task without a description lists a commandless shell until it finishes", () => {
    const started = fold(emptyAcpState(), { BackgroundTaskStarted: { task_id: "g", description: null } });
    expect(started.backgroundTasks).toMatchObject([{ taskId: "g", command: "", status: "running" }]);
    const done = fold(started, { BackgroundTaskFinished: { task_id: "g" } });
    expect(done.backgroundTasks).toMatchObject([{ taskId: "g", status: "completed" }]);
  });

  it("a stalled background agent still reads as active, since Progress never sets endedAt (#4001)", () => {
    const launched: AcpEvent = {
      BackgroundAgentLaunched: {
        agent_id: "a1",
        tool_call_id: "tc1",
        description: "map backend",
        prompt: "do the thing",
        model: "claude-opus-4-8",
        started_at: "2026-06-27T00:00:00Z",
      },
    };
    const progress = (status: string, tool_count: number, at: string): AcpEvent => ({
      BackgroundAgentProgress: { agent_id: "a1", status, tool_count, at },
    });

    const stalled = fold(emptyAcpState(), launched, progress("stalled", 1, "2026-06-27T00:01:00Z"));
    expect(stalled.backgroundAgents[0].endedAt).toBeNull();
    expect(hasActiveBackgroundAgent(stalled)).toBe(true);

    const resumed = fold(stalled, progress("running", 2, "2026-06-27T00:01:05Z"));
    expect(resumed.backgroundAgents[0].endedAt).toBeNull();
    expect(hasActiveBackgroundAgent(resumed)).toBe(true);
  });

  it("N prompts steered into one turn are all closed by its single Stopped", () => {
    let state = fold(emptyAcpState(), steering);
    for (const id of ["p1", "p2", "p3", "p4", "p5"]) {
      state = acpHookReducer(state, { kind: "user_prompt", id, text: id });
      expect(state.turnActive).toBe(true);
      state = applyReducedState(fold(state, prompt(id, id)), reduced(true));
      expect(state.turnActive).toBe(true);
    }
    expect(state).toMatchObject({ inflightPromptIds: [], promptSeq: 5 });
    state = applyReducedState(fold(state, stopped("prompt_complete")), reduced(false));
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

  it("an echo settles exactly its optimistic prompt id", () => {
    let state = acpHookReducer(emptyAcpState(), {
      kind: "user_prompt",
      id: "cmp-echo",
      text: "echo me",
    });
    expect(state.inflightPromptIds).toEqual(["cmp-echo"]);
    state = ev(state, 5, prompt("echo me", "cmp-echo"));
    expect(state).toMatchObject({
      inflightPromptIds: [],
      turnActive: true,
      promptSeq: 1,
    });
  });

  it("an idle session's own first prompt is not a steered continuation", () => {
    let state: AcpState = {
      ...fold(emptyAcpState(), steering),
      workerStopped: true,
      workerRestarting: true,
    };
    state = acpHookReducer(state, {
      kind: "user_prompt",
      id: "cmp-first",
      text: "first",
    });
    expect(state).toMatchObject({ turnActive: true, serverTurnActive: false });
    expect(fold(state, prompt("first", "cmp-first"))).toMatchObject({
      workerStopped: false,
      workerRestarting: false,
    });
  });

  it("a steered mid-turn prompt skips the per-turn resets", () => {
    const running: AcpState = {
      ...emptyAcpState(),
      promptCapabilities: {
        image: false,
        audio: false,
        embeddedContext: false,
        steering: true,
      },
      serverTurnActive: true,
      turnActive: true,
      cancelEscalatesAt: future,
    };
    expect(fold(running, prompt("steered")).cancelEscalatesAt).toBe(future);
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

describe("compaction reminder dismissal", () => {
  it("survives climbing usage and re-arms after a context boundary", () => {
    let state = acpHookReducer(fold(emptyAcpState(), usage(160_000)), {
      kind: "dismiss_compaction_reminder",
    });
    state = fold(state, usage(180_000));
    expect(state.compactionReminderDismissed?.used).toBe(160_000);
    state = fold(state, "ConversationCompacted", usage(20_000));
    expect(state.compactionReminderDismissed).toBeNull();
    state = fold(acpHookReducer(state, { kind: "dismiss_compaction_reminder" }), usage(30_000));
    expect(state.compactionReminderDismissed?.used).toBe(20_000);
  });

  it.each<AcpEvent>(["ConversationCompacted", "SessionCleared", reset(), switched])("re-arms after %o", (boundary) => {
    const state = acpHookReducer(fold(emptyAcpState(), usage(160_000)), {
      kind: "dismiss_compaction_reminder",
    });
    expect(fold(state, boundary, usage(170_000)).compactionReminderDismissed).toBeNull();
  });
});

it.each([
  ["dismiss_primer", { contextPrimerAvailable: { resetSeq: 12, reason: "reset" } }, "contextPrimerAvailable"],
  ["dismiss_mode_switch_failed", { modeSwitchFailed: { modeId: "b", reason: "d", at: past } }, "modeSwitchFailed"],
] as const)("acpHookReducer %s clears its notice", (kind, seed, field) => {
  expect(acpHookReducer({ ...emptyAcpState(), ...seed }, { kind })[field]).toBeNull();
});

describe("config options (#1403)", () => {
  const model = (current_value: string): ConfigOptionDescriptor => ({
    id: "model",
    name: "Model",
    category: "model",
    current_value,
    options: [
      { value: "claude-opus-4-7", name: "Opus" },
      { value: "claude-sonnet-4-6", name: "Sonnet" },
    ],
  });
  const effort: ConfigOptionDescriptor = {
    id: "effort",
    name: "Reasoning Effort",
    category: "thought_level",
    current_value: "default",
    options: [{ value: "high", name: "High" }],
  };
  const options = (current = "claude-opus-4-7"): AcpEvent => ({
    ConfigOptionsUpdated: { options: [model(current), effort] },
  });
  const failed = (config_id = "model", value = "claude-sonnet-4-6"): AcpEvent => ({
    ConfigOptionSwitchFailed: { config_id, value, reason: "transient" },
  });

  it("replaces the whole snapshot", () => {
    const state = fold(emptyAcpState(), options(), {
      ConfigOptionsUpdated: { options: [model("claude-sonnet-4-6")] },
    });
    expect(state.configOptions).toEqual([model("claude-sonnet-4-6")]);
  });

  it("records a failure without touching the options", () => {
    const before = fold(emptyAcpState(), options());
    const state = fold(before, failed());
    expect(state.configOptions).toBe(before.configOptions);
    expect(state.configOptionSwitchFailed).toEqual({
      configId: "model",
      value: "claude-sonnet-4-6",
      reason: "transient",
      at: expect.any(String),
    });
  });

  it("a failure clears the pending click; a confirming snapshot clears the failure", () => {
    let state: AcpState = {
      ...emptyAcpState(),
      pendingConfigOption: { configId: "model", value: "claude-sonnet-4-6" },
    };
    state = fold(state, failed());
    expect(state.pendingConfigOption).toBeNull();
    expect(fold(state, options()).configOptionSwitchFailed).not.toBeNull();
    expect(fold(state, options("claude-sonnet-4-6")).configOptionSwitchFailed).toBeNull();
  });

  it("AgentSwitched clears options and the failure; SessionCleared keeps them", () => {
    const state = fold(emptyAcpState(), options(), failed("effort", "high"));
    expect(fold(state, switched)).toMatchObject({
      configOptions: [],
      configOptionSwitchFailed: null,
      pendingConfigOption: null,
    });
    expect(fold(state, "SessionCleared").configOptions).toHaveLength(2);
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

describe("auth status", () => {
  const status = (kind: string, label: string, extra = {}) =>
    ({ AuthStatusUpdated: { status: { kind, label, ...extra } } }) as AcpEvent;

  it("holds the latest report and distinguishes absent from logged out", () => {
    // Never reported renders as nothing; the chip reads null as "say nothing".
    expect(emptyAcpState().authStatus).toBeNull();

    const reported = fold(emptyAcpState(), status("account", "Claude Max"));
    expect(reported.authStatus).toEqual({
      kind: "account",
      label: "Claude Max",
    });

    // A known logged-out state is a payload of its own, not an absence.
    const out = fold(reported, status("none", "Not logged in"));
    expect(out.authStatus).toEqual({ kind: "none", label: "Not logged in" });

    // An adapter that cannot report clears it rather than going stale.
    const cleared = fold(out, { AuthStatusUpdated: { status: null } });
    expect(cleared.authStatus).toBeNull();
  });

  it("keeps a kind added upstream later, so the label still renders", () => {
    const state = fold(emptyAcpState(), status("quantum", "Future Auth"));
    expect(state.authStatus?.label).toBe("Future Auth");
  });

  it("adopts the daemon's folded value, treating an omitted field as absent", () => {
    const base = fold(emptyAcpState(), status("api_key", "Anthropic API key"));
    const reduced = (auth?: unknown) =>
      ({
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
        auth_status: auth,
        turn_active: false,
        cancelling: false,
        compacting: false,
      }) as ReducedState;

    expect(applyReducedState(base, reduced({ kind: "account", label: "Claude Max" })).authStatus).toEqual({
      kind: "account",
      label: "Claude Max",
    });
    // A daemon that omits the field has nothing to report, so neither do we.
    expect(applyReducedState(base, reduced(undefined)).authStatus).toBeNull();
  });
});

describe("a refused launch answered after a recovery event", () => {
  const sent = (state: AcpState) => acpHookReducer(state, { kind: "user_prompt", id: "p-1", text: "hi" });
  const refused = (state: AcpState) =>
    acpHookReducer(state, {
      kind: "blocked_launch",
      message: "sandbox login required",
      cause: { kind: "sandbox_login_required" },
      promptId: "p-1",
    });
  const apply = (state: AcpState, event: AcpEvent) => applyEvent(state, { session_id: "s", seq: 1, event });

  it("sets the login cause when nothing recovered meanwhile", () => {
    expect(refused(sent(emptyAcpState())).startupCause).toEqual({ kind: "sandbox_login_required" });
  });

  it.each<[string, AcpEvent]>([
    ["AcpSessionAssigned", assigned],
    ["UserPromptSent", { UserPromptSent: { text: "hi" } } as AcpEvent],
  ])("ignores the cause when %s landed while the response was in flight", (_name, event) => {
    const state = refused(apply(sent(emptyAcpState()), event));
    expect(state.startupCause).toBeNull();
    expect(state.startupError).toBeNull();
  });

  it("keeps the guidance for a prompt sent after the recovery", () => {
    const recovered = apply(emptyAcpState(), assigned);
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

  it("holds the local list when the field is listed as unchanged", () => {
    const held = fold(emptyAcpState(), launched("a"));
    expect(applyReducedState(held, snapshot(undefined), ["background_agents"]).backgroundAgents).toBe(
      held.backgroundAgents,
    );
  });

  it("fills the web-only error from the matching subagent, else from the held record", () => {
    const child = {
      session_id: "c",
      parent_session_id: "s-1",
      parent_tool_call_id: "tool-a",
      state: "idle",
      stop_reason: "error",
      error: "boom",
      cancel_capable: false,
    } as SubagentRecord;
    const adopted = applyReducedState(emptyAcpState(), snapshot([wire("a"), wire("b")], [child]));
    expect(adopted.backgroundAgents.map((a) => a.error)).toEqual(["boom", null]);
    const held = { ...adopted, backgroundAgents: adopted.backgroundAgents.map((a) => ({ ...a, error: "kept" })) };
    expect(applyReducedState(held, snapshot([wire("b")])).backgroundAgents[0]!.error).toBe("kept");
  });

  it("keeps held records and only adds unknown ones when the snapshot predates the frames folded", () => {
    const held = { ...fold(emptyAcpState(), launched("a")), lastSeq: 9 };
    const next = applyReducedState(held, snapshot([wire("a", { status: "stopped" }), wire("b")]), [], 5);
    expect(next.backgroundAgents.map((a) => [a.agentId, a.status])).toEqual([
      ["a", "running"],
      ["b", "running"],
    ]);
  });

  it("stays idempotent when live events repeat what the snapshot already holds", () => {
    const adopted = {
      ...applyReducedState(emptyAcpState(), snapshot([wire("a", { status: "completed", ended_at: "t" })])),
      lastSeq: 5,
    };
    // A replayed launch at or below the folded seq is ignored; a completion past it lands on the same record.
    expect(ev({ ...adopted, lastSeq: 5 }, 3, launched("a")).backgroundAgents).toEqual(adopted.backgroundAgents);
    const done = ev(adopted, 6, { BackgroundAgentCompleted: { agent_id: "a", status: "completed", ended_at: "t" } });
    expect(done.backgroundAgents).toEqual(adopted.backgroundAgents);
  });
});
