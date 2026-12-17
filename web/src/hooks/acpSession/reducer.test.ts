import { describe, expect, it } from "vitest";

import {
  applyEvent,
  emptyAcpState,
  normaliseTurnState,
  type AcpFrame,
  type AcpState,
  type ActivityRow,
  type Approval,
  type Elicitation,
  type ToolCall,
} from "../../lib/acpTypes";
import type { ServerQueuedPrompt } from "../../lib/api";
import { classifyResolveResponse, reducer, type Action } from "./reducer";

const run = (state: AcpState, ...actions: Action[]) => actions.reduce(reducer, state);
const empty = emptyAcpState;

describe("classifyResolveResponse", () => {
  it.each([
    ["approval", true, 204, "", "resolved"],
    ["approval", false, 404, "no pending approval with nonce n-1", "resolved"],
    ["approval", false, 404, "No Pending Approval with nonce n-1", "resolved"],
    ["approval", false, 404, "no pending approval with nonce other-99", "error"],
    ["approval", false, 404, "session has no running agent", "error"],
    ["approval", false, 500, "boom", "error"],
    ["elicitation", true, 204, "", "resolved"],
    ["elicitation", false, 404, "no pending elicitation with nonce n-1", "resolved"],
    ["elicitation", false, 404, "no pending elicitation with nonce other", "error"],
    ["elicitation", false, 404, "no pending approval with nonce n-1", "error"],
  ] as const)("%s ok=%s %i %j -> %s", (target, ok, status, detail, kind) => {
    expect(classifyResolveResponse(target, ok, status, detail, "n-1").kind).toBe(kind);
  });

  it("names the status and target in the error message", () => {
    expect(classifyResolveResponse("approval", false, 404, "gone", "n")).toEqual({
      kind: "error",
      message: "Could not resolve approval (404). gone",
    });
    expect(classifyResolveResponse("elicitation", false, 500, "", "n")).toEqual({
      kind: "error",
      message: "Could not resolve question (500).",
    });
  });
});

describe("locally resolved cards", () => {
  const approval = (nonce: string) => ({ nonce }) as unknown as Approval;
  const elicitation = (nonce: string, withQuestion = false): Elicitation => ({
    mode: "form",
    nonce,
    message: "Pick",
    tool_call_id: null,
    questions: withQuestion
      ? [
          {
            field_key: "question_0",
            title: "Proceed?",
            required: true,
            kind: "single_select",
            options: [
              { value: "yes_internal", label: "Yes" },
              { value: "no_internal", label: "No" },
            ],
          },
        ]
      : [],
    requested_at: new Date().toISOString(),
    resolved: null,
  });

  it("an approval clears only its matching interaction error; an unknown nonce keeps it", () => {
    const state = reducer(
      { ...empty(), pendingApprovals: [approval("n-1"), approval("n-2")] },
      {
        kind: "error",
        message: "stale",
        target: { kind: "approval", nonce: "n-1" },
      },
    );
    const next = reducer(state, { kind: "approval_resolved_locally", nonce: "n-1" });
    expect(next.pendingApprovals.map((a) => a.nonce)).toEqual(["n-2"]);
    expect(next.interactionError).toBeNull();
    const noop = reducer(state, { kind: "approval_resolved_locally", nonce: "missing" });
    expect(noop.pendingApprovals).toHaveLength(2);
    expect(noop.interactionError?.message).toBe("stale");
  });

  it("an accepted elicitation drops the card and records an optimistic answer row (#2209)", () => {
    const state = { ...empty(), pendingElicitations: [elicitation("e-1", true), elicitation("e-2")] };
    const next = reducer(state, {
      kind: "elicitation_resolved_locally",
      nonce: "e-1",
      resolution: { action: "accept", answers: { question_0: "yes_internal" } },
    });
    expect(next.pendingElicitations.map((e) => e.nonce)).toEqual(["e-2"]);
    const row = next.optimisticRows.find((r) => r.kind === "elicitation_answered");
    expect(row?.id).toBe("elicitation-e-1");
    expect(row?.elicitationAnswers).toEqual([{ question: "Proceed?", answer: "Yes" }]);
    expect(next.activity).toHaveLength(0);
  });

  it.each([
    ["the card is already gone", [] as Elicitation[], "accept"],
    ["the question was declined", [elicitation("e-1", true)], "decline"],
  ] as const)("adds no answer row when %s", (_label, pending, action) => {
    const resolution =
      action === "accept" ? { action, answers: { question_0: "Yes" } } : ({ action } as { action: "decline" });
    const next = reducer(
      { ...empty(), pendingElicitations: [...pending] },
      { kind: "elicitation_resolved_locally", nonce: "e-1", resolution },
    );
    expect(next.optimisticRows.some((r) => r.kind === "elicitation_answered")).toBe(false);
  });

  it("keeps canonical typed and legacy failures through local and remote card resolution, including a failed HTTP retry", () => {
    const typed = {
      source: "local_prompt_result",
      operation: "prompt",
      runtime: "unknown",
      reported_code: -32603,
      observed_at_ms: 100,
    } as const;
    for (const evidence of [undefined, null, typed]) {
      for (const kind of ["approval", "elicitation"] as const) {
        for (const delivery of ["local", "remote"] as const) {
          const nonce = kind === "approval" ? "n-1" : "e-1";
          let failed = applyEvent(
            {
              ...empty(),
              pendingApprovals: [approval("n-1")],
              pendingElicitations: [elicitation("e-1")],
            },
            {
              session_id: "s",
              seq: 1,
              event: { PromptRuntimeError: { message: "canonical operation failed", evidence } },
            },
          );
          failed = applyEvent(failed, { session_id: "s", seq: 2, event: { Stopped: { reason: "prompt_failed" } } });
          const resolve = (state: AcpState, target: string): AcpState =>
            delivery === "local"
              ? reducer(
                  state,
                  kind === "approval"
                    ? { kind: "approval_resolved_locally", nonce: target }
                    : { kind: "elicitation_resolved_locally", nonce: target, resolution: { action: "decline" } },
                )
              : applyEvent(state, {
                  session_id: "s",
                  seq: 3,
                  event:
                    kind === "approval"
                      ? { ApprovalResolved: { nonce: target, decision: "Allow" } }
                      : { ElicitationResolved: { nonce: target, outcome: "Declined" } },
                });
          const direct = resolve(failed, nonce);
          expect(direct.lastError).toBe("canonical operation failed");
          expect(direct.lastErrorEvidence).toEqual(evidence ?? null);
          const retryFailed = reducer(failed, {
            kind: "error",
            message: "resolution HTTP request failed",
            target: { kind, nonce },
          });
          expect(retryFailed.lastError).toBe("canonical operation failed");
          expect(retryFailed.lastErrorEvidence).toEqual(evidence ?? null);
          expect(resolve(retryFailed, "other-nonce").interactionError?.message).toBe("resolution HTTP request failed");
          const resolved = resolve(retryFailed, nonce);
          expect(resolved.interactionError).toBeNull();
          expect(resolved.lastError).toBe("canonical operation failed");
          expect(resolved.lastErrorEvidence).toEqual(evidence ?? null);
          const delayed = reducer(resolved, {
            kind: "error",
            message: "late POST failure",
            target: { kind, nonce },
          });
          expect(delayed.interactionError).toBeNull();
          expect(delayed.lastError).toBe("canonical operation failed");
          const dismissedInteraction = reducer(retryFailed, { kind: "clear_error" });
          expect(dismissedInteraction.lastError).toBe("canonical operation failed");
          expect(dismissedInteraction.interactionError).toBeNull();
          expect(reducer(dismissedInteraction, { kind: "clear_error" }).lastError).toBeNull();
          const unscoped = reducer(failed, { kind: "error", message: "unrelated client request failed" });
          expect(resolve(unscoped, nonce).interactionError?.message).toBe("unrelated client request failed");
          const next = applyEvent(resolved, {
            session_id: "s",
            seq: 4,
            event: { UserPromptSent: { text: "next explicit request", prompt_id: "p2" } },
          });
          expect(next.lastError).toBeNull();
          expect(next.lastErrorEvidence).toBeNull();
          expect(next.interactionError).toBeNull();
          const boundaries: AcpFrame["event"][] = [
            "SessionCleared",
            { AgentSwitched: { from: "old", to: "new", reason: "explicit switch" } },
          ];
          for (const event of boundaries) {
            const cleared = applyEvent(retryFailed, { session_id: "s", seq: 4, event });
            expect(cleared.lastError).toBeNull();
            expect(cleared.lastErrorEvidence).toBeNull();
            expect(cleared.interactionError).toBeNull();
          }
        }
      }
    }
  });
});

describe("in-flight prompt settlement", () => {
  const sent = (id: string) => reducer(empty(), { kind: "user_prompt", id, text: "hi" });

  it("user_prompt records the id and shows the spinner immediately", () => {
    const state = sent("p1");
    expect(state.inflightPromptIds).toEqual(["p1"]);
    expect(state.turnActive).toBe(true);
    expect(state.serverTurnActive).toBe(false);
    expect(state.promptSeq).toBe(1);
  });

  it.each([
    ["prompt_send_rejected", true],
    ["settle_inflight_prompt", true],
    ["rollback_optimistic_prompt", false],
  ] as const)("%s settles its id (keeps overlay row: %s)", (kind, keepsRow) => {
    const next = reducer(sent("p1"), { kind, id: "p1" });
    expect(next.inflightPromptIds).toEqual([]);
    expect(next.turnActive).toBe(false);
    expect(next.optimisticRows.length > 0).toBe(keepsRow);
  });

  it("settling one prompt does not retire another or close a server-running turn", () => {
    const two = run(
      sent("p1"),
      { kind: "user_prompt", id: "p2", text: "second" },
      { kind: "settle_inflight_prompt", id: "p1" },
    );
    expect(two.inflightPromptIds).toEqual(["p2"]);
    expect(two.turnActive).toBe(true);

    const echoed = applyEvent(sent("p1"), {
      session_id: "s-1",
      seq: 1,
      event: { UserPromptSent: { text: "hi", prompt_id: "p1" } },
    });
    expect(reducer(echoed, { kind: "settle_inflight_prompt", id: "p1" }).turnActive).toBe(true);
  });

  it("a drained batch echo settles every merged id and their overlay rows (#5401)", () => {
    const three = run(
      sent("p1"),
      { kind: "user_prompt", id: "p2", text: "second" },
      { kind: "user_prompt", id: "p3", text: "third" },
      { kind: "user_prompt", id: "other", text: "still sending" },
    );
    const drained = applyEvent(three, {
      session_id: "s-1",
      seq: 1,
      event: { UserPromptSent: { text: "hi\n\nsecond\n\nthird", prompt_id: "p1", merged_prompt_ids: ["p2", "p3"] } },
    });
    expect(drained.inflightPromptIds).toEqual(["other"]);
    expect(drained.optimisticRows.map((r) => r.id)).toEqual(["p1", "other"]);
  });
});

describe("a labelled prompt whose row is gone", () => {
  const server = (row: Partial<ActivityRow>): ActivityRow => ({
    id: "a1",
    kind: "user_prompt",
    text: "earlier",
    at: "2026-12-16T10:00:00.000Z",
    ...row,
  });
  it.each([
    ["is added back after the last row", [server({})], ["p1"]],
    ["is not added when its server row landed", [server({ id: "p1" })], []],
    ["is not added when it landed merged into another", [server({ mergedPromptIds: ["p1"] })], []],
  ] as const)("%s", (_label, activity, ids) => {
    for (const kind of ["mark_prompt_not_sent", "mark_prompt_unconfirmed"] as const) {
      const next = reducer({ ...empty(), activity: [...activity] }, { kind, id: "p1", text: "lost" });
      expect(next.optimisticRows.map((r) => r.id)).toEqual(ids);
      if (ids.length) expect(next.optimisticRows[0]).toMatchObject({ text: "lost", afterId: "a1" });
    }
  });
});

describe("where a sent prompt is anchored", () => {
  it.each([
    [
      "after the last row",
      { activity: [{ id: "a1", kind: "message", text: "", at: "" } as ActivityRow], lastSeq: 3 },
      "a1",
    ],
    ["first, in an empty transcript", { lastSeq: 3 }, null],
    ["nowhere yet, before any history loaded", {}, undefined],
  ] as const)("a failed send is placed %s", (_label, loaded, afterId) => {
    const state = run(
      { ...empty(), ...loaded },
      { kind: "user_prompt", id: "p1", text: "hi" },
      {
        kind: "mark_prompt_unconfirmed",
        id: "p1",
        text: "hi",
      },
    );
    expect(state.optimisticRows.find((r) => r.id === "p1")).toMatchObject({ unconfirmed: true });
    expect(state.optimisticRows.find((r) => r.id === "p1")?.afterId).toBe(afterId);
  });
});

describe("a reset", () => {
  it("keeps Not sent and Not confirmed rows, which may be a prompt's only copy, and drops the rest", () => {
    const state = run(
      empty(),
      { kind: "user_prompt", id: "waiting", text: "still sending" },
      { kind: "keep_not_sent_prompt", id: "refused", text: "refused" },
      { kind: "user_prompt", id: "lost", text: "no answer" },
      { kind: "mark_prompt_unconfirmed", id: "lost", text: "no answer" },
      { kind: "reset" },
    );
    expect(state.optimisticRows.map((r) => [r.id, !!r.notSent, !!r.unconfirmed])).toEqual([
      ["refused", true, false],
      ["lost", false, true],
    ]);
    expect(state.activity).toEqual([]);
  });
});

describe("prompt queue", () => {
  const serverRow = (id: string, seq: number, text: string, atts?: ServerQueuedPrompt["attachments"]) => ({
    id,
    seq,
    text,
    created_at: "2026-01-01T00:00:00.000Z",
    ...(atts ? { attachments: atts } : {}),
  });
  const image = { kind: "image" as const, mimeType: "image/png", dataB64: "REALBYTES", name: "a.png" };

  it("enqueue appends pending rows; edit, dequeue, confirm, and clear mutate them", () => {
    let s = run(
      empty(),
      { kind: "enqueue_prompt", id: "a", text: "first", attachments: [image] },
      { kind: "enqueue_prompt", id: "b", text: "second", attachments: [] },
    );
    expect(s.queuedPrompts.map((q) => [q.id, q.text, q.pending])).toEqual([
      ["a", "first", true],
      ["b", "second", true],
    ]);
    expect(s.queuedPrompts[0]?.attachments?.[0]?.name).toBe("a.png");
    expect(s.queuedPrompts[1]).not.toHaveProperty("attachments");
    s = run(
      s,
      { kind: "edit_queued_prompt", id: "b", text: "edited" },
      { kind: "confirm_queued_prompt", id: "b" },
      { kind: "dequeue_prompt", id: "a" },
    );
    expect(s.queuedPrompts).toMatchObject([{ id: "b", text: "edited", pending: false }]);
    expect(reducer(s, { kind: "clear_queue", ids: new Set(["b"]) }).queuedPrompts).toEqual([]);
  });

  it("server prompt rows settle their own and merged ids when the live frame was missed (#5401)", () => {
    const row = (id: string, mergedPromptIds?: string[]) => ({
      id,
      kind: "user_prompt" as const,
      at: "2026-01-01T00:00:00Z",
      text: id,
      ...(mergedPromptIds ? { mergedPromptIds } : {}),
    });
    const pending = (...ids: string[]) =>
      run(empty(), ...ids.map((id): Action => ({ kind: "user_prompt", id, text: id })));

    const idle = reducer(pending("p1", "p2", "p3"), {
      kind: "transcript_snapshot",
      rows: [row("p1", ["p2", "p3"])],
    });
    expect(idle.inflightPromptIds).toEqual([]);
    expect(idle.optimisticRows).toEqual([]);
    expect(idle.turnActive).toBe(false);

    const busy = reducer(pending("p1", "p2", "direct"), { kind: "transcript_snapshot", rows: [row("p1", ["p2"])] });
    expect(busy.inflightPromptIds).toEqual(["direct"]);
    expect(busy.optimisticRows.map((r) => r.id)).toEqual(["direct"]);

    const older = reducer(pending("p2"), { kind: "prepend", rows: [row("p1", ["p2"])], oldestSeq: 0 });
    expect(older.inflightPromptIds).toEqual([]);
    expect(older.optimisticRows).toEqual([]);
  });

  it("hydrate replaces confirmed rows with the server snapshot but keeps in-flight ones", () => {
    const local = run(
      empty(),
      { kind: "enqueue_prompt", id: "old", text: "gone from server" },
      { kind: "confirm_queued_prompt", id: "old" },
      { kind: "enqueue_prompt", id: "inflight", text: "just typed" },
    );
    const next = reducer(local, {
      kind: "hydrate_server_queue",
      rows: [serverRow("a", 0, "one"), serverRow("b", 1, "two")],
    });
    expect(next.queuedPrompts.map((q) => q.text)).toEqual(["one", "two", "just typed"]);
  });

  it("hydrate retires the optimistic row and spinner of a prompt the queue holds, and only those (#5401)", () => {
    const local = run(
      empty(),
      { kind: "user_prompt", id: "lost-response", text: "queued during compact" },
      { kind: "user_prompt", id: "direct", text: "dispatched, echo not here yet" },
    );
    const next = reducer(local, { kind: "hydrate_server_queue", rows: [serverRow("lost-response", 0, "queued")] });
    expect(next.inflightPromptIds).toEqual(["direct"]);
    expect(next.optimisticRows.map((r) => r.id)).toEqual(["direct"]);
    expect(next.turnActive).toBe(true);

    const idle = reducer(run(empty(), { kind: "user_prompt", id: "lost-response", text: "x" }), {
      kind: "hydrate_server_queue",
      rows: [serverRow("lost-response", 0, "x")],
    });
    expect(idle.optimisticRows).toEqual([]);
    expect(idle.turnActive).toBe(false);
  });

  it("a late queued response does not duplicate a row hydration already added", () => {
    const hydrated = reducer(empty(), { kind: "hydrate_server_queue", rows: [serverRow("q1", 0, "one")] });
    const late = run(
      hydrated,
      { kind: "enqueue_prompt", id: "q1", text: "one" },
      { kind: "confirm_queued_prompt", id: "q1" },
    );
    expect(late.queuedPrompts.map((q) => q.id)).toEqual(["q1"]);
  });

  it("a late queued response restores local attachment bytes on a hydrated row", () => {
    const ref = { id: "att1", kind: "image" as const, mime_type: "image/png", name: "a.png", size: 9 };
    const hydrated = reducer(empty(), { kind: "hydrate_server_queue", rows: [serverRow("q1", 0, "srv", [ref])] });
    expect(hydrated.queuedPrompts[0]?.attachments?.[0]?.dataB64).toBe("");

    const late = reducer(hydrated, { kind: "enqueue_prompt", id: "q1", text: "local", attachments: [image] });
    expect(late.queuedPrompts).toHaveLength(1);
    expect(late.queuedPrompts[0]).toMatchObject({ id: "q1", text: "srv" });
    expect(late.queuedPrompts[0]?.attachments?.[0]?.dataB64).toBe("REALBYTES");

    const again = reducer(late, { kind: "hydrate_server_queue", rows: [serverRow("q1", 0, "srv", [ref])] });
    expect(again.queuedPrompts).toHaveLength(1);
    expect(again.queuedPrompts[0]?.attachments?.[0]?.dataB64).toBe("REALBYTES");
  });

  it("hydrate keeps local attachment bytes, else builds a metadata-only view", () => {
    const ref = { id: "att1", kind: "image" as const, mime_type: "image/png", name: "a.png", size: 9 };
    const local = run(empty(), { kind: "enqueue_prompt", id: "q1", text: "img", attachments: [image] });
    const kept = reducer(local, { kind: "hydrate_server_queue", rows: [serverRow("q1", 0, "img", [ref])] });
    expect(kept.queuedPrompts[0]?.attachments?.[0]?.dataB64).toBe("REALBYTES");

    const reloaded = reducer(empty(), {
      kind: "hydrate_server_queue",
      rows: [serverRow("q2", 0, "reloaded", [{ ...ref, kind: "resource", mime_type: "text/plain", name: "n.txt" }])],
    });
    expect(reloaded.queuedPrompts[0]?.attachments?.[0]).toMatchObject({
      kind: "resource",
      mimeType: "text/plain",
      name: "n.txt",
      dataB64: "",
    });
  });
});

describe("config options", () => {
  const set = (value: string): Action => ({ kind: "set_pending_config_option", configId: "model", value });
  const clearIf = (value: string): Action => ({
    kind: "clear_pending_config_option_if_match",
    configId: "model",
    value,
  });

  it.each([
    ["set records the latest click", [set("a"), set("b")], { configId: "model", value: "b" }],
    ["clear drops it", [set("a"), { kind: "clear_pending_config_option" }], null],
    ["a matching failure clears it", [set("a"), clearIf("a")], null],
    [
      "a stale failure keeps the newer click (#1403)",
      [set("a"), set("b"), clearIf("a")],
      { configId: "model", value: "b" },
    ],
    ["a failure with nothing pending is a no-op", [clearIf("a")], null],
  ] as [string, Action[], unknown][])("%s", (_label, actions, expected) => {
    expect(run(empty(), ...actions).pendingConfigOption).toEqual(expected);
  });

  it("normaliseTurnState backfills config-option fields missing from an older entry", () => {
    const stale = { ...empty() } as Record<string, unknown>;
    delete stale.configOptions;
    delete stale.configOptionSwitchFailed;
    delete stale.pendingConfigOption;
    const next = normaliseTurnState(stale as unknown as AcpState);
    expect([next.configOptions, next.configOptionSwitchFailed, next.pendingConfigOption]).toEqual([[], null, null]);
  });
});

describe("recent-first paging", () => {
  const prompt = (seq: number, text: string): AcpFrame => ({
    session_id: "s",
    seq,
    event: { UserPromptSent: { text } },
  });
  const promptRow = (seq: number, text: string): ActivityRow => ({
    id: `user-seq-${seq}`,
    kind: "user_prompt",
    text,
    at: "2026-01-01T00:00:00Z",
  });

  it("the tail seeds oldestSeq once; live frames never lower it", () => {
    const s = run(
      empty(),
      { kind: "frames", frames: [prompt(5, "e"), prompt(6, "f")], oldestSeq: 5 },
      { kind: "frames", frames: [prompt(7, "g")], oldestSeq: 7 },
    );
    expect(s.oldestSeq).toBe(5);
  });

  it("prepend adds older rows and lowers oldestSeq without touching queue or approvals", () => {
    let s = run(
      empty(),
      { kind: "frames", frames: [prompt(5, "e")], rows: [promptRow(5, "e")], oldestSeq: 5 },
      { kind: "enqueue_prompt", id: "q-1", text: "queued" },
    );
    const approvals = [{ nonce: "n1" } as unknown as Approval];
    s = reducer({ ...s, pendingApprovals: approvals }, { kind: "prepend", rows: [promptRow(2, "b")], oldestSeq: 2 });
    expect(s.oldestSeq).toBe(2);
    expect(s.activity.map((r) => r.id)).toEqual(["user-seq-2", "user-seq-5"]);
    expect(s.queuedPrompts.map((q) => q.text)).toEqual(["queued"]);
    expect(s.pendingApprovals).toBe(approvals);
  });

  it("handshake backfills empty fields but never overwrites loaded values", () => {
    const caps: AcpFrame = {
      session_id: "s",
      seq: 1,
      event: { PromptCapabilities: { image: true, audio: false, embedded_context: true } },
    };
    const loaded = { image: false, audio: false, embeddedContext: false, steering: false };
    const kept = reducer({ ...empty(), promptCapabilities: loaded }, { kind: "handshake", frames: [caps] });
    expect(kept.promptCapabilities).toEqual(loaded);
    const filled = reducer(empty(), { kind: "handshake", frames: [caps] });
    expect(filled.promptCapabilities).toEqual({ image: true, audio: false, embeddedContext: true, steering: false });
    expect(filled.activity).toHaveLength(0);
    expect(filled.sessionAssigned).toBe(false);
    const assigned: AcpFrame = { session_id: "s", seq: 2, event: { AcpSessionAssigned: { acp_session_id: "acp-1" } } };
    expect(reducer(empty(), { kind: "handshake", frames: [caps, assigned] }).sessionAssigned).toBe(true);
  });
});

describe("prepend seam dedupe (#2711)", () => {
  const tc = (over: Partial<ToolCall> & { id: string }): ToolCall => ({
    name: "Read",
    kind: "read",
    args_preview: "{}",
    started_at: "2024-01-01T00:00:00Z",
    ...over,
  });
  const startRow = (tool: ToolCall): ActivityRow => ({
    id: `start-${tool.id}`,
    kind: "tool_start",
    text: tool.name,
    toolCallId: tool.id,
    tool,
    at: tool.started_at,
  });
  const tail = () => ({
    ...empty(),
    activity: [
      startRow(tc({ id: "call_X", name: "tool call", kind: "other", args_preview: "" })),
      { id: "done-call_X", kind: "tool_complete", text: "done", toolCallId: "call_X", at: "2024-01-01T00:05:00Z" },
    ] as ActivityRow[],
  });
  const starts = (rows: ActivityRow[], id: string) =>
    rows.filter((r) => r.kind === "tool_start" && r.toolCallId === id);

  it("merges the older page's real start into the tail's synthesized start", () => {
    const real = startRow(tc({ id: "call_X", args_preview: '{"path":"/etc/hosts"}' }));
    const merged = starts(reducer(tail(), { kind: "prepend", rows: [real], oldestSeq: 5 }).activity, "call_X");
    expect(merged).toHaveLength(1);
    expect(merged[0]!.tool).toMatchObject({ name: "Read", kind: "read", started_at: "2024-01-01T00:00:00Z" });
  });

  it("prepends a non-overlapping older start as its own row", () => {
    const other = startRow(tc({ id: "call_Y", name: "Bash", kind: "execute" }));
    const next = reducer(tail(), { kind: "prepend", rows: [other], oldestSeq: 5 });
    expect(starts(next.activity, "call_Y")).toHaveLength(1);
    expect(starts(next.activity, "call_X")).toHaveLength(1);
  });
});

describe("a restart of a start in progress", () => {
  const frame = (seq: number, event: AcpFrame["event"]): Action => ({
    kind: "frame",
    frame: { session_id: "s", seq, event },
  });
  const stop = (seq: number, reason = "user_stopped") => frame(seq, { Stopped: { reason } });
  // Acknowledges a restart requested before any of these frames.
  const restarted: Action = { kind: "restart_started", epoch: 0 };
  const assigned = (seq: number) => frame(seq, { AcpSessionAssigned: { acp_session_id: "acp-2" } });
  it.each<[string, Action[], boolean, boolean]>([
    ["its stop applied first doesn't read as a stopped Worker", [stop(1), restarted], false, true],
    ["its stop applied after doesn't either", [restarted, stop(1)], false, true],
    [
      "a real Stop after the replacement is assigned latches again",
      [stop(1), restarted, assigned(2), stop(3)],
      true,
      false,
    ],
    [
      "an acknowledgement landing after the assignment doesn't re-arm it",
      [stop(1), assigned(2), restarted, stop(3)],
      true,
      false,
    ],
    [
      "an acknowledgement landing after a startup error doesn't re-arm it",
      [frame(1, { AgentStartupError: { message: "boom" } }), restarted, stop(2)],
      true,
      false,
    ],
    [
      "a startup error ends it",
      [restarted, frame(1, { AgentStartupError: { message: "boom" } }), stop(2)],
      true,
      false,
    ],
    ["another stop ends it", [restarted, stop(1, "idle_auto_stop"), stop(2)], true, false],
  ])("%s", (_label, actions, workerStopped, restartInFlight) => {
    const state = run(empty(), ...actions);
    expect([state.workerStopped, state.restartInFlight]).toEqual([workerStopped, restartInFlight]);
  });

  const failed: Action = { kind: "restart_failed", epoch: 0, message: "Server returned 500." };
  it.each<[string, Action[], string | null, boolean]>([
    ["a failure after its stop keeps the stop and names the reason", [stop(1), failed], "Server returned 500.", true],
    ["a failure after the restart already ended is ignored", [stop(1), assigned(2), failed], null, false],
    ["the replacement's assignment clears it", [stop(1), failed, assigned(2)], null, false],
    ["the next restart clears it", [stop(1), failed, restarted], null, false],
    ["sending again clears it", [stop(1), failed, { kind: "user_prompt", text: "hi" }], null, true],
  ])("%s", (_label, actions, restartFailure, workerStopped) => {
    const state = run(empty(), ...actions);
    expect([state.restartFailure, state.workerStopped]).toEqual([restartFailure, workerStopped]);
  });

  const startupError = (seq: number) => frame(seq, { AgentStartupError: { message: "boom" } });
  it.each<[string, Action[], boolean]>([
    ["a replacement's startup error after the acknowledgement", [restarted, startupError(1)], true],
    ["a failure answered after the replacement's startup error", [stop(1), startupError(2), failed], true],
    ["a startup error with no restart", [startupError(1)], false],
    ["a failure after the restart already ended without an error", [stop(1), assigned(2), failed], false],
    [
      "a failed Retry",
      [startupError(1), { kind: "restart_started", epoch: 1, retriedError: "boom" }, startupError(2)],
      false,
    ],
    ["sending again clears it", [restarted, startupError(1), frame(2, { UserPromptSent: { text: "hi" } })], false],
    ["the next restart clears it", [restarted, startupError(1), { kind: "restart_started", epoch: 1 }], false],
  ])("%s", (_label, actions, expected) => {
    expect(run(empty(), ...actions).restartFailedStart).toBe(expected);
  });
});

describe("a Retry of a startup error", () => {
  const frame = (seq: number, event: AcpFrame["event"]): Action => ({
    kind: "frame",
    frame: { session_id: "s", seq, event },
  });
  const failed = (seq: number, message: string) => frame(seq, { AgentStartupError: { message } });
  const retry = (epoch = 1): Action => ({ kind: "restart_started", epoch, retriedError: "boom" });
  // [startupError, retriedError, restartInFlight] after a first failure, then these.
  it.each<[string, Action[], [string | null, string | null, boolean]]>([
    ["starting it hides the error and keeps what it retries", [retry()], [null, "boom", true]],
    ["its own stop doesn't end it", [retry(), frame(2, { Stopped: { reason: "user_stopped" } })], [null, "boom", true]],
    ["typing during it keeps it", [retry(), { kind: "user_prompt", text: "hi" }], [null, "boom", true]],
    ["a stale one is ignored", [retry(0)], ["boom", null, false]],
    [
      "the Agent starting ends it",
      [retry(), frame(2, { AcpSessionAssigned: { acp_session_id: "a" } })],
      [null, null, false],
    ],
    ["a new error ends it and keeps what it retried", [retry(), failed(2, "worse")], ["worse", "boom", false]],
    [
      "a refusal fails like the start it retried",
      [retry(), { kind: "restart_failed", epoch: 1, message: "capacity full" }],
      ["capacity full", "boom", false],
    ],
    [
      "a startup line restart's error isn't a Retry's",
      [{ kind: "restart_started", epoch: 1 }, failed(2, "worse")],
      ["worse", null, false],
    ],
    [
      "a prompt echo during it keeps it",
      [retry(), frame(2, { UserPromptSent: { text: "hi", prompt_id: "p1" } })],
      [null, "boom", true],
    ],
    [
      "a later error with no Retry is a first failure again",
      [retry(), failed(2, "worse"), failed(3, "other")],
      ["other", null, false],
    ],
    [
      "sending after a failed Retry clears it",
      [retry(), failed(2, "worse"), { kind: "user_prompt", text: "hi" }],
      [null, null, false],
    ],
  ])("%s", (_label, actions, expected) => {
    const state = run(empty(), failed(1, "boom"), ...actions);
    expect([state.startupError, state.retriedError, state.restartInFlight]).toEqual(expected);
  });
});

describe("a diagnosed startup cause", () => {
  const frame = (seq: number, event: AcpFrame["event"]): Action => ({
    kind: "frame",
    frame: { session_id: "s", seq, event },
  });
  const gone = (seq: number) =>
    frame(seq, { AgentStartupError: { message: "removed", cause: { kind: "container_missing" } } });
  const failed = (seq: number) => frame(seq, { AgentStartupError: { message: "boom" } });
  const retry: Action = { kind: "restart_started", epoch: 1, retriedError: "boom" };
  // [cause kind, startupError, retriedError, restartInFlight] after these.
  it.each<[string, Action[], [string | null, string | null, string | null, boolean]]>([
    ["the typed event sets it", [gone(1)], ["container_missing", "removed", null, false]],
    [
      "an unknown kind reads as none",
      [frame(1, { AgentStartupError: { message: "x", cause: { kind: "later" } as never } })],
      [null, "x", null, false],
    ],
    ["a later untyped error replaces it", [gone(1), failed(2)], [null, "boom", null, false]],
    ["it replaces an earlier untyped error", [failed(1), gone(2)], ["container_missing", "removed", null, false]],
    [
      "it ends a Retry without comparing errors",
      [failed(1), retry, gone(2)],
      ["container_missing", "removed", null, false],
    ],
    [
      "Recreate's hand-off to the startup line clears it",
      [gone(1), { ...retry, retriedError: "removed" }],
      [null, null, "removed", true],
    ],
    [
      "a refused restart after it is untyped",
      [gone(1), { ...retry, retriedError: "removed" }, { kind: "restart_failed", epoch: 1, message: "no" }],
      [null, "no", "removed", false],
    ],
    ["sending clears it", [gone(1), { kind: "user_prompt", text: "hi" }], [null, null, null, false]],
    [
      "a new turn clears it",
      [gone(1), frame(2, { UserPromptSent: { text: "hi", prompt_id: "p" } })],
      [null, null, null, false],
    ],
    [
      "the Agent starting clears it",
      [gone(1), frame(2, { AcpSessionAssigned: { acp_session_id: "a" } })],
      [null, null, null, false],
    ],
    [
      "an Agent switch clears it",
      [gone(1), frame(2, { AgentSwitched: { from: "claude", to: "codex", reason: "manual" } })],
      [null, null, null, false],
    ],
  ])("%s", (_label, actions, expected) => {
    const state = run(empty(), ...actions);
    expect([state.startupCause?.kind ?? null, state.startupError, state.retriedError, state.restartInFlight]).toEqual(
      expected,
    );
  });
});

describe("integration lost", () => {
  const frame = (seq: number, event: AcpFrame["event"]): Action => ({
    kind: "frame",
    frame: { session_id: "s", seq, event },
  });
  const lost = (seq: number) => frame(seq, { IntegrationLost: { reason: { kind: "proxy_exited" } } });
  it.each<[string, Action[], boolean]>([
    ["the event sets it without a startup error", [lost(1)], true],
    ["the Agent starting clears it", [lost(1), frame(2, { AcpSessionAssigned: { acp_session_id: "a" } })], false],
    [
      "a new turn keeps it, as the daemon does",
      [lost(1), frame(2, { UserPromptSent: { text: "hi", prompt_id: "p" } })],
      true,
    ],
  ])("%s", (_label, actions, set) => {
    const state = run(empty(), ...actions);
    expect(state.integrationLost).toEqual(set ? { kind: "proxy_exited" } : null);
    expect(state.startupError).toBeNull();
  });

  it("a new turn retires advisories except the degraded-proxy banner", () => {
    const notice = (seq: number, title: string, key?: string) =>
      frame(seq, { SessionNotice: { severity: "warning", title, description: null, key } });
    const state = run(
      empty(),
      notice(1, "Fake features unavailable", "proxy-degraded"),
      notice(2, "stale"),
      frame(3, { UserPromptSent: { text: "hi", prompt_id: "p" } }),
    );
    expect(state.sessionNotices.map((n) => n.title)).toEqual(["Fake features unavailable"]);
  });

  it("later notices do not evict the degraded-proxy banner, and a turn keeps it", () => {
    const notice = (seq: number, title: string, key?: string) =>
      frame(seq, { SessionNotice: { severity: "warning", title, description: null, key } });
    const state = run(
      empty(),
      notice(1, "Fake features unavailable", "proxy-degraded"),
      notice(2, "a"),
      notice(3, "b"),
      notice(4, "c"),
      notice(5, "d"),
    );
    expect(state.sessionNotices.map((n) => n.title)).toEqual(["Fake features unavailable", "c", "d"]);
    const next = run(state, frame(6, { UserPromptSent: { text: "hi", prompt_id: "p" } }));
    expect(next.sessionNotices.map((n) => n.title)).toEqual(["Fake features unavailable"]);
  });

  it("a worker assignment retires the degraded-proxy banner until the notice is re-asserted", () => {
    const notice = (seq: number, title: string, key?: string) =>
      frame(seq, { SessionNotice: { severity: "warning", title, description: null, key } });
    const assigned = frame(2, { AcpSessionAssigned: { acp_session_id: "a" } });
    const degraded = notice(1, "Fake features unavailable", "proxy-degraded");
    expect(run(empty(), degraded, assigned).sessionNotices).toEqual([]);
    expect(
      run(empty(), degraded, assigned, notice(3, "Fake features unavailable", "proxy-degraded")).sessionNotices.map(
        (n) => n.title,
      ),
    ).toEqual(["Fake features unavailable"]);
  });

  it("a worker assignment retires a failed adapter install but keeps a finished one", () => {
    const setup = (seq: number, severity: string, title: string) =>
      frame(seq, { SessionNotice: { severity, title, description: null, key: "adapter-setup" } });
    const assigned = frame(3, { AcpSessionAssigned: { acp_session_id: "a" } });
    expect(run(empty(), setup(1, "error", "Couldn't install claude-agent-acp."), assigned).sessionNotices).toEqual([]);
    expect(
      run(empty(), setup(1, "info", "Installed claude-agent-acp."), assigned).sessionNotices.map((n) => n.title),
    ).toEqual(["Installed claude-agent-acp."]);
  });
});

describe("reconnect cursor", () => {
  const chunk = (seq: number): AcpFrame => ({
    session_id: "s-1",
    seq,
    ts: "2026-01-01T00:00:00Z",
    event: { AgentMessageChunk: { text: "x" } },
  });

  it("advances from raw frames, so chunks without a reduced_state keep it current", () => {
    const next = run(empty(), { kind: "frame", frame: chunk(5) }, { kind: "frame", frame: chunk(6) });
    expect(next.lastSeq).toBe(6);
  });
});

describe("bounded reset rows (#6787)", () => {
  const msg = (seq: number, text: string): ActivityRow => ({ id: `msg-${seq}`, kind: "message", text, at: "t" });
  const texts = (s: AcpState) => s.activity.map((r) => `${r.id}:${r.text}`);
  // A message straddling base_seq is one row per chunk, so the snapshot never holds half of a row.
  const older = [msg(9, "Hel"), msg(10, "lo ")];
  const snapshotRows = [msg(11, "wor"), msg(12, "ld")];
  const whole = ["msg-9:Hel", "msg-10:lo ", "msg-11:wor", "msg-12:ld"];

  it.each([
    ["snapshot, then the older page", true],
    ["older page, then the snapshot", false],
  ])("assembles a message across base_seq: %s", (_label, snapshotFirst) => {
    const start = empty();
    const next = snapshotFirst
      ? run(start, { kind: "transcript_snapshot", rows: snapshotRows }, { kind: "prepend", rows: older, oldestSeq: 9 })
      : run(
          start,
          { kind: "frames", frames: [], rows: [...older, msg(11, "wor")], oldestSeq: 9 },
          { kind: "transcript_snapshot", rows: snapshotRows },
        );
    expect(texts(next)).toEqual(whole);
  });

  it("drop_rows clears the rows and their cursor but keeps control state", () => {
    const held: AcpState = { ...empty(), activity: older, oldestSeq: 9, lastSeq: 12, serverTurnActive: true };
    expect(run(held, { kind: "drop_rows" })).toMatchObject({
      activity: [],
      oldestSeq: 0,
      lastSeq: 12,
      serverTurnActive: true,
    });
  });
});
