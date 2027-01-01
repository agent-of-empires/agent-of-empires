import { describe, expect, it } from "vitest";
import { currentControlSnapshot } from "../../../tests/helpers/acpControlSnapshot";

import {
  applyEvent,
  emptyAcpState,
  type AcpFrame,
  type AcpState,
  type ActivityRow,
  type Approval,
  type Elicitation,
  type FormElicitation,
  type StartupCause,
  type ProviderSwitchOutcome,
} from "../../lib/acpTypes";
import type { ServerQueuedPrompt } from "../../lib/api";
import { classifyResolveResponse, reducer, type Action } from "./reducer";

const run = (state: AcpState, ...actions: Action[]) => actions.reduce(reducer, state);
const empty = emptyAcpState;

describe("provider switch outcome projection", () => {
  const pending: ProviderSwitchOutcome = {
    version: 1,
    switch_id: "old",
    session_id: "s-1",
    provider: "vertex",
    revision: 3,
    state: "pending",
    committed: true,
    context_reset: null,
    reason: "awaiting_prompt",
    validation: null,
    successor_switch_id: null,
  };

  it("keeps independent confirmation through capped transcript reset and ignores stale revisions", () => {
    const initial = reducer(empty(), { kind: "provider_switch_outcome", outcome: pending });
    const afterReset = run(initial, { kind: "reset" }, { kind: "drop_rows" });
    expect(afterReset.providerSwitchOutcome).toBe(pending);
    expect(afterReset.turnActive).toBe(false);
    expect(afterReset.contextPrimerAvailable).toBeNull();
    expect(reducer(afterReset, { kind: "provider_switch_outcome", outcome: { ...pending, revision: 2 } })).toBe(
      afterReset,
    );
    const validated: ProviderSwitchOutcome = {
      ...pending,
      revision: 4,
      state: "validated",
      context_reset: false,
      reason: null,
      validation: { kind: "agent_prompt_completed", request_id: "4", stop_reason: "end_turn", evidence_seq: 80 },
    };
    const settled = reducer(afterReset, { kind: "provider_switch_outcome", outcome: validated });
    expect(reducer(settled, { kind: "provider_switch_outcome", outcome: pending })).toBe(settled);
  });

  it("never lets a retired switch or an unavailable old id replace a newer switch", () => {
    const newer = { ...pending, switch_id: "new", revision: 1 };
    const current = run(
      empty(),
      { kind: "provider_switch_outcome", outcome: pending },
      { kind: "provider_switch_outcome", outcome: newer },
    );
    expect(reducer(current, { kind: "provider_switch_outcome", outcome: { ...pending, revision: 100 } })).toBe(current);
    expect(reducer(current, { kind: "provider_switch_unavailable", switchId: "old" })).toBe(current);
    const gone = reducer(current, { kind: "provider_switch_unavailable", switchId: "new" });
    expect(gone.providerSwitchOutcome).toBeNull();
    expect(gone.providerSwitchUnavailable).toBe(true);
    expect(reducer(gone, { kind: "provider_switch_outcome", outcome: newer })).toBe(gone);
  });

  it("recovers a temporary status-store failure at the same durable revision", () => {
    const initial = reducer(empty(), { kind: "provider_switch_outcome", outcome: pending });
    const unavailable = reducer(initial, { kind: "provider_switch_unavailable", switchId: "old", temporary: true });
    expect(unavailable.providerSwitchOutcome).toBe(pending);
    expect(unavailable.providerSwitchUnavailable).toBe(true);
    const recovered = reducer(unavailable, { kind: "provider_switch_outcome", outcome: pending });
    expect(recovered.providerSwitchUnavailable).toBeNull();
    expect(recovered.providerSwitchOutcome).toBe(pending);
  });

  it("keeps pending confirmation on a bare terminal without inferring validation", () => {
    const initial = reducer(empty(), { kind: "provider_switch_outcome", outcome: pending });
    const terminal: AcpFrame = {
      session_id: "s-1",
      seq: 10,
      event: { Stopped: { reason: "prompt_complete" } },
    };
    expect(reducer(initial, { kind: "frame", frame: terminal }).providerSwitchOutcome).toBe(pending);
  });

  it("does not manufacture a reset row or primer from outcome snapshots", () => {
    const outcome: ProviderSwitchOutcome = { ...pending, state: "reset", context_reset: true };
    const current = run(
      empty(),
      { kind: "provider_switch_outcome", outcome },
      { kind: "provider_switch_outcome", outcome },
    );
    expect(current.activity).toEqual([]);
    expect(current.contextPrimerAvailable).toBeNull();
  });
});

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

  it.each<[Record<string, string>, string]>([
    [{ question_0: "yes_internal", question_0__other: " later " }, "Yes; Other: later"],
    [{ question_0__other: "later" }, "later"],
  ])("the optimistic row for %j reads %s", (answers, answer) => {
    const card = elicitation("e-1", true) as FormElicitation;
    card.questions.push({
      field_key: "question_0__other",
      required: false,
      kind: "free_text",
      options: [],
      other_for: "question_0",
    });
    const next = reducer(
      { ...empty(), pendingElicitations: [card] },
      { kind: "elicitation_resolved_locally", nonce: "e-1", resolution: { action: "accept", answers } },
    );
    expect(next.optimisticRows[0]?.elicitationAnswers).toEqual([{ question: "Proceed?", answer }]);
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
  const sent = (id: string) => {
    const receipt = currentControlSnapshot(empty(), { ready: true });
    const live = reducer(empty(), { kind: "reduced_state", state: receipt.state, seq: receipt.seq, unchanged: [] });
    return reducer(live, { kind: "user_prompt", id, text: "hi" });
  };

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
  const row = (id: string, ...rest: Partial<ActivityRow>[]) => server({ id, ...Object.assign({}, ...rest) });
  const sent = (...actions: Action[]) =>
    run({ ...empty(), activity: [server({})] }, { kind: "user_prompt", id: "p1", text: "lost" }, ...actions);
  const refuse: Action = { kind: "mark_prompt_not_sent", id: "p1", text: "lost", reason: "403" };
  const land: Action = { kind: "transcript_append", row: row("p1", { text: "lost" }) };
  const label = (outcome: "notSent" | "outcomeUnknown"): Action => ({
    kind: "transcript_patch",
    row: row("p1", { text: "lost", promptSeq: 4, [outcome]: true, sendFailure: "worker gone" }),
  });
  const labels = (s: AcpState) =>
    s.optimisticRows
      .concat(s.activity)
      .flatMap((r) => (r.notSent ? [[r.id, "notSent"]] : r.outcomeUnknown ? [[r.id, "outcomeUnknown"]] : []));
  const restore: Action = { kind: "unsent_prompt_restored", id: "p1", message: "Refused" };
  const unconfirmed: Action = { kind: "mark_prompt_unconfirmed", id: "p1", text: "lost", message: "Not confirmed" };
  it.each([
    ["a refusal before the server row lands", [refuse, land, label("notSent")], "notSent"],
    ["a refusal after the server row landed", [land, refuse, label("notSent")], "notSent"],
    ["a refusal after the Daemon's label", [land, label("notSent"), refuse], "notSent"],
    ["text back in the composer", [land, label("notSent"), restore], "notSent"],
    ["text back before the Daemon's label", [restore, land, label("notSent")], "notSent"],
    ["no confirmation before the Daemon's label", [unconfirmed, land, label("outcomeUnknown")], "outcomeUnknown"],
    ["no confirmation after the Daemon's label", [land, label("outcomeUnknown"), unconfirmed], "outcomeUnknown"],
  ] as [string, Action[], string][])("%s leaves one label, the Daemon's, and no strip", (_label, actions, want) => {
    const state = sent(...actions);
    expect(labels(state)).toEqual([["p1", want]]);
    expect(state.optimisticRows).toEqual([]);
    expect(state.interactionError).toBeNull();
  });

  it("says in the strip why text went back to the composer, and drops its row", () => {
    const state = sent(restore);
    expect(state.optimisticRows).toEqual([]);
    expect(state.interactionError?.message).toBe("Refused");
    expect(sent(restore, land).interactionError?.message).toBe("Refused");
  });

  it.each([
    ["its own id", [], land],
    ["its own id, already there", [land], null],
    ["a merged id", [], { kind: "transcript_append", row: row("m1", { mergedPromptIds: ["p1"] }) }],
  ] as [string, Action[], Action | null][])(
    "raises an unconfirmed send's message once its server row lands under %s without a label",
    (_label, before, landing) => {
      const next = sent(...before, unconfirmed, ...(landing ? [landing] : []));
      expect(next.optimisticRows).toEqual([]);
      expect(next.interactionError?.message).toBe("Not confirmed");
    },
  );

  it("keeps a landed unconfirmed send's message when a Not sent row lands with it", () => {
    const refused: Action = { kind: "keep_not_sent_prompt", id: "p2", text: "refused" };
    const rows = [row("p1", { text: "lost" }), row("p2", { text: "refused", notSent: true })];
    const next = sent(unconfirmed, refused, { kind: "frames", frames: [], rows });
    expect(next.optimisticRows).toEqual([]);
    expect(next.interactionError?.message).toBe("Not confirmed");
  });

  it("keeps a refusal on a landed row the Daemon says nothing about, until it does or a retry lands", () => {
    const at = (promptSeq: number): Action => ({
      kind: "transcript_patch",
      row: row("p1", { text: "lost", promptSeq }),
    });
    const failed = { row_id: "p1", failure: { outcome: "unknown" as const, reason: "worker gone", attempt: 4 } };
    const frame: AcpFrame = { session_id: "s", seq: 5, event: { PromptHandoffFailed: failed } };
    const held = sent(refuse, at(4), at(4));
    expect(labels(held)).toEqual([["p1", "notSent"]]);
    expect(labels(run(held, { kind: "frame", frame }))).toEqual([["p1", "outcomeUnknown"]]);
    expect(labels(run(held, at(7)))).toEqual([]);
    expect(labels(run(held, { kind: "dismiss_labelled_prompt", id: "p1", attempt: 4 }))).toEqual([]);
  });

  it("dismisses only the attempt shown when a failed retry lands before the click", () => {
    const retry: Action = { kind: "transcript_patch", row: row("p1", { text: "lost", promptSeq: 9, notSent: true }) };
    const state = sent(land, label("notSent"), retry, { kind: "dismiss_labelled_prompt", id: "p1", attempt: 4 });
    expect(labels(state)).toEqual([["p1", "notSent"]]);
    expect(state.dismissedLabels).toEqual([]);
  });

  it("remembers the dismissed label's attempt through a reset", () => {
    const dismiss: Action = { kind: "dismiss_labelled_prompt", id: "p1", attempt: 4 };
    expect(sent(land, label("notSent"), dismiss, { kind: "reset" }).dismissedLabels).toEqual(["p1@4"]);
    expect(sent(land, dismiss).dismissedLabels).toEqual([]);
    // Put back takes the attempt's row out of the transcript, labelled or not.
    expect(sent(land, label("notSent"), { ...dismiss, remove: true }).dismissedLabels).toEqual([
      "p1@4",
      "p1@4:put-back",
    ]);
    const landed: Action = { kind: "transcript_append", row: row("p1", { text: "lost", promptSeq: 4 }) };
    expect(sent(landed, { ...dismiss, remove: true }).dismissedLabels).toEqual(["p1@4:put-back"]);
    // A row cached before the upgrade has no seq; its browser copy carries the fallback cursor.
    const cached: Action = {
      kind: "dismiss_labelled_prompt",
      id: "p1",
      attempt: undefined,
      browserLabel: 7,
      remove: true,
    };
    expect(sent(land, cached).dismissedLabels).toEqual(["p1@undefined:put-back"]);
  });

  it("labels a held prompt from a raw failure, whose row the replayed page lacks, for its own attempt only", () => {
    const held = sent({ kind: "transcript_append", row: row("p1", { text: "lost", promptSeq: 4 }) });
    const failed = (seq: number, attempt: number): AcpFrame => ({
      session_id: "s",
      seq,
      event: { PromptHandoffFailed: { row_id: "p1", failure: { outcome: "refused", reason: "worker gone", attempt } } },
    });
    const later = row("later", { text: "next" });
    expect(labels(run(held, { kind: "frames", frames: [failed(90, 4)], rows: [later] }))).toEqual([["p1", "notSent"]]);
    expect(labels(run(held, { kind: "frame", frame: failed(90, 4) }))).toEqual([["p1", "notSent"]]);
    expect(labels(run(held, { kind: "frame", frame: failed(90, 3) }))).toEqual([]);
    const retried = row("p1", { text: "lost", promptSeq: 95 });
    expect(labels(run(held, { kind: "frames", frames: [failed(90, 4)], rows: [retried] }))).toEqual([]);
  });

  it.each([
    ["an older page", (rows: ActivityRow[]): Action => ({ kind: "prepend", rows, oldestSeq: 1 })],
    ["a reloaded tail", (rows: ActivityRow[]): Action => ({ kind: "frames", frames: [], rows })],
  ])("labels a prompt in %s read before its failure was stored, for its own attempt only", (_name, page) => {
    const failure = { outcome: "refused" as const, reason: "worker gone", attempt: 4 };
    const event = { PromptHandoffFailed: { row_id: "p1", failure } };
    const failed = run(emptyAcpState(), { kind: "frame", frame: { session_id: "s", seq: 90, event } });
    expect(labels(run(failed, page([row("p1", { promptSeq: 4 })])))).toEqual([["p1", "notSent"]]);
    expect(labels(run(failed, page([row("p1", { promptSeq: 95 })])))).toEqual([]);
  });

  it("keeps one row for a prompt repeated across pages, so a later retry clears its label", () => {
    const failedAt = (promptSeq: number) => row("p1", { text: "lost", promptSeq, notSent: true });
    const paged = run(
      emptyAcpState(),
      { kind: "frames", frames: [], rows: [failedAt(40), row("later")], oldestSeq: 30 },
      { kind: "prepend", rows: [row("first"), failedAt(40)], oldestSeq: 1 },
    );
    expect(paged.activity.map((r) => r.id)).toEqual(["first", "p1", "later"]);
    const retried = run(paged, { kind: "transcript_patch", row: row("p1", { text: "lost", promptSeq: 60 }) });
    expect(labels(retried)).toEqual([]);
  });

  describe("a prompt whose attempts arrive out of order", () => {
    const attempt = (promptSeq: number, rest: Partial<ActivityRow> = {}) => row("p1", { promptSeq }, rest);
    const failure = { outcome: "refused" as const, reason: "worker gone", attempt: 4 };
    const failed: Action = {
      kind: "frame",
      frame: { session_id: "s", seq: 5, event: { PromptHandoffFailed: { row_id: "p1", failure } } },
    };
    const page = (r: ActivityRow): Action => ({ kind: "frames", frames: [], rows: [r] });
    const older = (r: ActivityRow): Action => ({ kind: "prepend", rows: [r], oldestSeq: 1 });
    const patch = (r: ActivityRow): Action => ({ kind: "transcript_patch", row: r });
    const first = attempt(4, { notSent: true });
    it.each([
      ["a replayed page read before the live retry", [patch(first), failed, patch(attempt(60)), page(attempt(4))]],
      ["a replayed page that has the label", [patch(first), failed, patch(attempt(60)), page(first)]],
      ["an older page that has the retry", [patch(first), failed, older(attempt(60))]],
      ["a live update older than the page", [page(attempt(60)), failed, patch(first)]],
    ] as [string, Action[]][])("keeps the later one after %s", (_name, actions) => {
      const next = run(emptyAcpState(), ...actions);
      expect(next.activity.map((r) => [r.id, r.promptSeq])).toEqual([["p1", 60]]);
      expect(labels(next)).toEqual([]);
    });

    it("holds a failure once, however often it is replayed", () => {
      expect(run(emptyAcpState(), failed, failed).failedHandoffs).toEqual([{ row_id: "p1", failure }]);
    });
  });

  it("is added back after the last row, with its text", () => {
    const next = sent({ kind: "rollback_optimistic_prompt", id: "p1" }, refuse);
    expect(next.optimisticRows[0]).toMatchObject({ text: "lost", afterId: "a1", sendFailure: "403" });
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

  it("hydrate retires the optimistic row and spinner of a prompt the queue holds, and only those (#5401)", () => {
    const local = run(
      empty(),
      { kind: "user_prompt", id: "lost-response", text: "queued during compact" },
      { kind: "user_prompt", id: "direct", text: "dispatched, echo not here yet" },
    );
    const next = reducer(local, {
      kind: "hydrate_server_queue",
      rows: [serverRow("lost-response", 0, "queued")],
      queueAtRead: local.queuedPrompts,
    });
    expect(next.inflightPromptIds).toEqual(["direct"]);
    expect(next.optimisticRows.map((r) => r.id)).toEqual(["direct"]);
    expect(next.turnActive).toBe(true);

    const pending = run(empty(), { kind: "user_prompt", id: "lost-response", text: "x" });
    const idle = reducer(pending, {
      kind: "hydrate_server_queue",
      rows: [serverRow("lost-response", 0, "x")],
      queueAtRead: pending.queuedPrompts,
    });
    expect(idle.optimisticRows).toEqual([]);
    expect(idle.turnActive).toBe(false);
  });

  it("a late queued response restores local attachment bytes on a hydrated row", () => {
    const ref = { id: "att1", kind: "image" as const, mime_type: "image/png", name: "a.png", size: 9 };
    const initial = empty();
    const hydrated = reducer(initial, {
      kind: "hydrate_server_queue",
      rows: [serverRow("q1", 0, "srv", [ref])],
      queueAtRead: initial.queuedPrompts,
    });
    expect(hydrated.queuedPrompts[0]?.attachments?.[0]?.dataB64).toBe("");

    const late = reducer(hydrated, {
      kind: "enqueue_prompt",
      id: "q1",
      text: "local",
      attachments: [image],
    });
    expect(late.queuedPrompts).toHaveLength(1);
    expect(late.queuedPrompts[0]).toMatchObject({ id: "q1", text: "srv" });
    expect(late.queuedPrompts[0]?.attachments?.[0]?.dataB64).toBe("REALBYTES");

    const again = reducer(late, {
      kind: "hydrate_server_queue",
      rows: [serverRow("q1", 0, "srv", [ref])],
      queueAtRead: late.queuedPrompts,
    });
    expect(again.queuedPrompts).toHaveLength(1);
    expect(again.queuedPrompts[0]?.attachments?.[0]?.dataB64).toBe("REALBYTES");
  });
});

describe("recent-first paging", () => {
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
      "a missing sign-in ending a Retry still compares errors",
      [failed(1), retry, frame(2, { AgentStartupError: { message: "boom", cause: { kind: "auth_required" } } })],
      ["auth_required", "boom", "boom", false],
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
      "a current ready projection clears it",
      [gone(1), currentControlSnapshot(empty(), { ready: true }, 2)],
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

  const unreadable: StartupCause = {
    kind: "sandbox_config_unreadable",
    path: "/sandbox/s-1/.claude",
    repair: "sudo chown -R 1000:1000 /sandbox/s-1/.claude",
  };
  const published = (seq: number) => frame(seq, { AgentStartupError: { message: "denied", cause: unreadable } });
  const answered: Action = { kind: "restart_failed", epoch: 1, message: "Server returned 500." };
  it.each<[string, Action[]]>([
    ["event, then the 500", [published(2), answered]],
    ["500, then the event", [answered, published(2)]],
    ["two events, then the 500", [published(2), published(3), answered]],
  ])("keeps a Retry's unreadable config cause, with no sent message stopped: %s", (_label, actions) => {
    const state = run(empty(), failed(1), retry, ...actions);
    expect(state.startupCause).toEqual(unreadable);
    expect(state.restartFailedStart).toBe(false);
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
  const ready = (seq: number): Action => currentControlSnapshot(empty(), { ready: true }, seq);
  it.each<[string, Action[], boolean, boolean]>([
    ["its stop applied first doesn't read as a stopped Worker", [stop(1), restarted], false, true],
    ["its stop applied after doesn't either", [restarted, stop(1)], false, true],
    [
      "a real Stop after the replacement's current receipt latches again",
      [stop(1), restarted, ready(2), stop(3)],
      true,
      false,
    ],
    [
      "an acknowledgement landing after the current receipt doesn't re-arm it",
      [stop(1), ready(2), restarted, stop(3)],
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
    [
      "an Agent switch ends it, ignoring a delayed restart acknowledgement",
      [stop(1), frame(2, { AgentSwitched: { from: "claude", to: "codex", reason: "manual" } }), restarted, stop(3)],
      true,
      false,
    ],
  ])("%s", (_label, actions, workerStopped, restartInFlight) => {
    const state = run(empty(), ...actions);
    expect([state.workerStopped, state.restartInFlight]).toEqual([workerStopped, restartInFlight]);
  });

  it("respects a pending Native constructor until the current receipt retires it", () => {
    const retry = run(empty(), { kind: "restart_started", epoch: 0, retriedError: "boom" });
    const pending = currentControlSnapshot(retry, { ready: false, wakeEligible: true }, 2);
    pending.state.establishment_revision = Array<number>(32).fill(1);
    const stopRetry: Action = { kind: "retry_stopped", epoch: 0 };
    const live = reducer(retry, pending);
    expect(reducer(live, stopRetry)).toBe(live);
    expect(reducer(reducer(retry, stopRetry), pending).workerStopped).toBe(false);
    const retired = currentControlSnapshot(live, { ready: false, wakeEligible: false }, 3);
    retired.state.establishment_revision = null;
    const stopped = reducer(reducer(live, retired), stopRetry);
    expect([stopped.workerStopped, stopped.restartInFlight]).toEqual([true, false]);
  });

  it("restores Retry from a current pending receipt while keeping stale acknowledgement epochs fenced", () => {
    const retry = run(empty(), { kind: "restart_started", epoch: 0, retriedError: "boom" });
    const stopped = reducer(retry, { kind: "retry_stopped", epoch: 0 });
    const restore: Action = { kind: "retry_pending_restore", epoch: 1, retriedError: "boom" };
    expect(reducer(stopped, restore)).toBe(stopped);
    const pending = currentControlSnapshot(stopped, { ready: false, wakeEligible: true }, 2);
    pending.state.establishment_revision = Array<number>(32).fill(1);
    const live = reducer(stopped, pending);
    const restored = reducer(live, restore);
    expect([restored.restartInFlight, restored.retriedError, restored.restartEpoch, restored.workerStopped]).toEqual([
      true,
      "boom",
      1,
      false,
    ]);
    expect(reducer(restored, restarted)).toBe(restored);
    expect(reducer(restored, { kind: "restart_failed", epoch: 0, message: "late" })).toBe(restored);
    expect(reducer(restored, { kind: "retry_stopped", epoch: 1 })).toBe(restored);
    const available = reducer(restored, ready(3));
    expect(reducer(available, restore)).toBe(available);
  });

  it("retires a durable startup Retry and ignores stale acknowledgements", () => {
    const retry = run(empty(), { kind: "restart_started", epoch: 0, retriedError: "boom" }, stop(1));
    expect(reducer(retry, { kind: "retry_stopped", epoch: 1 })).toBe(retry);
    const stopped = reducer(retry, { kind: "retry_stopped", epoch: 0 });
    expect([stopped.workerStopped, stopped.restartInFlight, stopped.retriedError, stopped.restartEpoch]).toEqual([
      true,
      false,
      null,
      1,
    ]);
    // The durable row retires local Retry, never creates a native write or wake receipt.
    expect(stopped.nativeSnapshotSeq).toBe(retry.nativeSnapshotSeq);
    expect(stopped.promptWakeEligible).toBe(retry.promptWakeEligible);
    expect(stopped.establishmentRevision).toBe(retry.establishmentRevision);
    expect(reducer(stopped, restarted)).toBe(stopped);
    expect(reducer(stopped, { kind: "restart_failed", epoch: 0, message: "late" })).toBe(stopped);
    const laterError = reducer(stopped, frame(2, { AgentStartupError: { message: "new failure" } }));
    expect(reducer(laterError, { kind: "restart_failed", epoch: 0, message: "late" })).toBe(laterError);
    const next = reducer(stopped, { kind: "restart_started", epoch: 1, retriedError: "new failure" });
    expect(reducer(next, { kind: "retry_stopped", epoch: 0 })).toBe(next);
    expect(reducer(next, { kind: "restart_failed", epoch: 0, message: "late" })).toBe(next);
    const live = reducer(next, ready(2));
    expect(reducer(live, { kind: "retry_stopped", epoch: 1 })).toBe(live);
    expect([live.workerStopped, live.restartInFlight]).toEqual([false, false]);
    const ordinary = reducer(empty(), restarted);
    expect(reducer(ordinary, { kind: "retry_stopped", epoch: 0 })).toBe(ordinary);
  });

  const failed: Action = { kind: "restart_failed", epoch: 0, message: "Server returned 500." };
  it.each<[string, Action[], string | null, boolean]>([
    ["a failure after its stop keeps the stop and names the reason", [stop(1), failed], "Server returned 500.", true],
    ["a failure after the restart already ended is ignored", [stop(1), ready(2), failed], null, false],
    ["the replacement's current receipt clears it", [stop(1), failed, ready(2)], null, false],
    ["the next restart clears it", [stop(1), failed, restarted], null, false],
  ])("%s", (_label, actions, restartFailure, workerStopped) => {
    const state = run(empty(), ...actions);
    expect([state.restartFailure, state.workerStopped]).toEqual([restartFailure, workerStopped]);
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
    ["historical assignment keeps it", [lost(1), frame(2, { AcpSessionAssigned: { acp_session_id: "a" } })], true],
    [
      "Agent switch clears it",
      [lost(1), frame(2, { AgentSwitched: { from: "claude", to: "codex", reason: "manual" } })],
      false,
    ],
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

  it("a current diagnostic snapshot clears loss and fences covered loss and switch frames", () => {
    const prior = run(empty(), lost(1));
    const recovered = currentControlSnapshot({ ...prior, integrationLost: null }, { ready: true }, 3);
    expect(run(prior, recovered, lost(2)).integrationLost).toBeNull();

    const latestLoss = currentControlSnapshot(prior, { ready: false }, 3);
    const switched = frame(2, { AgentSwitched: { from: "claude", to: "codex", reason: "manual" } });
    expect(run(prior, latestLoss, switched).integrationLost).toEqual({ kind: "proxy_exited" });
    expect(run(prior, recovered, lost(4)).integrationLost).toEqual({ kind: "proxy_exited" });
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

  it("only current projection retires the degraded-proxy banner after assignment", () => {
    const degraded = (seq: number) =>
      frame(seq, {
        SessionNotice: {
          severity: "warning",
          title: "Fake features unavailable",
          description: null,
          key: "proxy-degraded",
        },
      });
    const assigned = frame(2, { AcpSessionAssigned: { acp_session_id: "a" } });
    const state = run(empty(), degraded(1), assigned);
    expect(state.sessionNotices.map((n) => n.title)).toEqual(["Fake features unavailable"]);
    const ready = currentControlSnapshot({ ...state, sessionNotices: [] }, { ready: true }, 3);
    expect(run(state, ready).sessionNotices).toEqual([]);
    expect(run(state, ready, degraded(4)).sessionNotices.map((n) => n.title)).toEqual(["Fake features unavailable"]);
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

  it("a reset keeps the only copies: pending queue rows, Not sent and Not confirmed rows", () => {
    const image = { kind: "image" as const, mimeType: "image/png", dataB64: "BYTES", name: "a.png" };
    const before = run(
      empty(),
      { kind: "user_prompt", id: "p1", text: "in flight" },
      { kind: "user_prompt", id: "p2", text: "refused" },
      { kind: "mark_prompt_not_sent", id: "p2", text: "refused" },
      { kind: "user_prompt", id: "p3", text: "unanswered" },
      { kind: "mark_prompt_unconfirmed", id: "p3", text: "unanswered" },
      { kind: "enqueue_prompt", id: "q1", text: "pending", attachments: [image] },
      { kind: "enqueue_prompt", id: "q2", text: "confirmed" },
      { kind: "confirm_queued_prompt", id: "q2" },
      { kind: "removal_unresolved", id: "q2", unresolved: true },
    );
    const reset = run(before, { kind: "reset" });
    expect(reset.unresolvedRemovals).toEqual(["q2"]);
    expect(reset.optimisticRows.map((r) => r.id)).toEqual(["p2", "p3"]);
    expect(reset.queuedPrompts).toMatchObject([{ id: "q1", pending: true, attachments: [image] }]);
    expect(reset.turnActive).toBe(false);
  });

  it("clear_error with a message leaves any other error alone", () => {
    const failed = run(empty(), { kind: "error", message: "not queued" });
    expect(run(failed, { kind: "clear_error", message: "other" })).toBe(failed);
    expect(run(failed, { kind: "clear_error", message: "not queued" }).interactionError).toBeNull();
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
