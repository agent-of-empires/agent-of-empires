// Structured view wire types mirroring `src/acp/state.rs`; permissive so new Rust variants don't break the UI.

import type { DiffComment } from "../components/diff/comments/types";

export type ApprovalDecision = "Allow" | "AllowAlways" | "Deny" | "Cancelled";

export type SessionMode = "Default" | "Plan" | "AcceptEdits" | "BypassPermissions";

export type PlanStepStatus = "Pending" | "InProgress" | "Done" | "Cancelled";

export interface PlanStep {
  id: string;
  title: string;
  detail?: string | null;
  status: PlanStepStatus;
}

export interface Plan {
  plan_id: string;
  version: number;
  steps: PlanStep[];
}

export interface ToolCall {
  id: string;
  name: string;
  /** Wire tool identity from `ToolCallStarted`; never retitled, so classification can key on it. */
  raw_name?: string;
  /** ACP ToolKind, lowercased. */
  kind: string;
  args_preview: string;
  /** The `prompt` argument in full, present only when `args_preview` was cut at the ingest cap. */
  prompt?: string;
  started_at: string; // ISO-8601 from chrono
  /** Parent `Task` call for sub-agent tool calls. */
  parent_tool_call_id?: string;
  memory_recall?: MemoryRecall | null;
  /** Header the card renders from; absent for a tool no profile or agent described. */
  tool_presentation?: ToolPresentation | null;
  /** Structured diffs from ACP `ToolCallContent::Diff` (Codex `apply_patch`); preferred over the args shape. */
  diffs?: DiffPreview[] | null;
}

export interface ToolPresentation {
  /** A lucide kebab-case name; an unknown one renders the default icon. */
  icon?: string;
  label?: string;
  primary?: string;
  chips?: string[];
  role?: "todo_list" | "workflow";
  /** Input arguments the card leaves out of its input block. */
  omit_args?: string[];
  /** Built by AoE rather than sent by the agent; never replaces the agent's own header. */
  synthesized?: true;
}

/** Newer wins, except a synthesized header never replaces one the agent sent. */
export function mergeToolPresentation(
  incoming: ToolPresentation | null | undefined,
  prev: ToolPresentation | null | undefined,
): ToolPresentation | null | undefined {
  return incoming?.synthesized && prev && !prev.synthesized ? prev : (incoming ?? prev);
}

export interface MemoryRecall {
  /** "recall" (file list) or "synthesize" (text body). */
  mode: string;
  paths?: string[];
  synthesized_text?: string | null;
}

export interface DiffPreview {
  path: string;
  old_text?: string | null;
  new_text?: string | null;
  created_at: string;
}

export type ToolOutputBlock =
  | { kind: "text"; text: string }
  | {
      kind: "image";
      mime_type: string;
      data?: string | null;
      uri?: string | null;
    }
  | { kind: "audio"; mime_type: string; data?: string | null }
  | {
      kind: "resource_link";
      uri: string;
      name: string;
      mime_type?: string | null;
    }
  | {
      kind: "resource";
      uri: string;
      mime_type?: string | null;
      text?: string | null;
      data?: string | null;
    };

export interface RateLimitInfo {
  status: string;
  /** Null when the agent never attributed a reset to the rejected window; show `status` instead. */
  resets_at: string | null;
  kind: string;
}

export interface SessionUsage {
  used: number;
  size: number;
  /** Cumulative session cost, when reported. */
  cost?: { amount: number; currency: string } | null;
}

export interface AvailableCommand {
  name: string;
  description: string;
  /** The command takes free-form arguments after the name. */
  accepts_input: boolean;
  /** Argument hint the agent advertises, e.g. `[reconnect|enable|disable]`. */
  input_hint?: string;
}

/** Unknown categories arrive as bare strings (Rust `Other` is untagged). */
export type ConfigOptionCategory = "mode" | "model" | "thought_level" | (string & {});

export interface ConfigOptionChoice {
  value: string;
  name: string;
  description?: string | null;
}

/** Each `ConfigOptionsUpdated` replaces the whole list. */
export interface ConfigOptionDescriptor {
  id: string;
  name: string;
  description?: string | null;
  category: ConfigOptionCategory;
  current_value: string;
  options: ConfigOptionChoice[];
}

export interface ConfigOptionSwitchFailure {
  configId: string;
  value: string;
  reason: string;
  /** The event that reported it: the same refusal can come again. */
  seq?: number;
  at: string;
  /** Its notice was dismissed; the daemon still reports it. */
  dismissed?: boolean;
  /** Earlier failures of other options, still open, newest first. They have none of their own. */
  earlier?: ConfigOptionSwitchFailure[];
}

/** Every failure still open, newest first. */
export function openFailures(failure: ConfigOptionSwitchFailure | null | undefined): ConfigOptionSwitchFailure[] {
  if (!failure) return [];
  const { earlier = [], ...newest } = failure;
  return [newest, ...earlier];
}

export function joinFailures([newest, ...earlier]: ConfigOptionSwitchFailure[]): ConfigOptionSwitchFailure | null {
  return newest ? { ...newest, earlier } : null;
}

/** Names one refusal in `dismissedFailures`: the same one after another try has another event. */
export function failureKey({ configId, value, seq }: Pick<ConfigOptionSwitchFailure, "configId" | "value" | "seq">) {
  return JSON.stringify([seq, configId, value]);
}

/** Mirrors `ConfigOptionSwitchFailure::is_about`: "effort" also stands for an effort option of unknown id. */
function isAbout(failure: ConfigOptionSwitchFailure, option: ConfigOptionDescriptor): boolean {
  return option.id === failure.configId || (failure.configId === "effort" && option.category === "thought_level");
}

/** The daemon's failures, each with what this browser knows about it. */
function adoptFailures(
  { configOptionSwitchFailed, dismissedFailures }: AcpState,
  reported: ReducedState["config_option_switch_failed"],
): ConfigOptionSwitchFailure | null {
  const known = new Map(openFailures(configOptionSwitchFailed).map((f) => [failureKey(f), f]));
  const now = new Date().toISOString();
  const wire = reported ? [reported, ...(reported.earlier ?? [])] : [];
  return joinFailures(
    wire.map(({ config_id: configId, value, reason, seq }) => {
      const key = failureKey({ configId, value, seq });
      const at = known.get(key)?.at ?? now;
      return { configId, value, reason, seq, at, dismissed: dismissedFailures.includes(key) };
    }),
  );
}

export type ApprovalOptionKind = "allow_once" | "allow_always" | "reject_once" | "reject_always";

export interface ApprovalOption {
  option_id: string;
  name: string;
  kind: ApprovalOptionKind;
  /** Markdown shown while the option is focused. */
  preview?: string | null;
}

export interface Approval {
  nonce: string;
  tool_call: ToolCall;
  destructive: boolean;
  /** Absent on approvals replayed from older event logs. */
  options?: ApprovalOption[];
  /** The options are answers rather than a permission vocabulary; post back the picked `option_id`. */
  choice?: boolean;
  /** Full ExitPlanMode markdown; `tool_call.args_preview` may truncate it. */
  plan?: string;
  requested_at: string;
  resolved?: {
    decision: ApprovalDecision;
    message?: string | null;
    resolved_at: string;
  } | null;
}

export type ElicitationFieldKind = "free_text" | "single_select" | "multi_select" | "number" | "integer" | "boolean";

export interface ElicitationOption {
  value: string;
  label: string;
  description?: string | null;
  preview?: string | null;
}

/** Mirror of the untagged Rust `AnswerValue`. */
export type AnswerValue = string | string[] | number | boolean;

export interface ElicitationQuestion {
  field_key: string;
  title?: string | null;
  description?: string | null;
  required: boolean;
  kind: ElicitationFieldKind;
  options: ElicitationOption[];
  min_items?: number | null;
  max_items?: number | null;
  min_length?: number | null;
  max_length?: number | null;
  pattern?: string | null;
  /** Format annotation (`email`, `uri`, `date`, ...), mapped to an input type. */
  format?: string | null;
  minimum?: number | null;
  maximum?: number | null;
  default?: AnswerValue | null;
  /** Field key of the question this free-text box is the "Other" answer of. */
  other_for?: string | null;
}

/** The non-blank text typed in `question`'s "Other" box. */
export function otherText(
  question: ElicitationQuestion,
  questions: ElicitationQuestion[],
  answerOf: (fieldKey: string) => AnswerValue | undefined,
): string | undefined {
  const other = questions.find((q) => q.other_for === question.field_key);
  const text = other && answerOf(other.field_key);
  return typeof text === "string" ? text.trim() || undefined : undefined;
}

/** Mirror of `Elicitation` in src/acp/elicitations.rs. */
interface ElicitationBase {
  nonce: string;
  message: string;
  title?: string | null;
  description?: string | null;
  tool_call_id?: string | null;
  requested_at: string;
  resolved?: {
    outcome: ElicitationOutcome;
    resolved_at: string;
  } | null;
}

export interface FormElicitation extends ElicitationBase {
  mode: "form";
  questions: ElicitationQuestion[];
}

export interface UrlElicitation extends ElicitationBase {
  mode: "url";
  url: string;
  elicitation_id: string;
}

export type Elicitation = FormElicitation | UrlElicitation;

/** Older peers and caches send forms without a `mode`. */
export function withElicitationMode(e: Elicitation): Elicitation {
  return (e as Partial<Elicitation>).mode ? e : ({ ...e, mode: "form" } as Elicitation);
}

export type ElicitationOutcome = "Accepted" | "Declined" | "Cancelled";

export type ElicitationResolution =
  | { action: "accept"; answers: Record<string, AnswerValue> }
  | { action: "open" }
  | { action: "decline" }
  | { action: "cancel" };

export interface ElicitationAnswer {
  question: string;
  answer: string;
}

export function isElicitationAnswersPayload(value: unknown): value is ElicitationAnswer[] {
  return (
    Array.isArray(value) &&
    value.length > 0 &&
    value.every(
      (x) =>
        typeof x === "object" &&
        x !== null &&
        typeof (x as ElicitationAnswer).question === "string" &&
        typeof (x as ElicitationAnswer).answer === "string",
    )
  );
}

// Written as an escape so the em dash never appears literally in source; mirrors src/acp/elicitations.rs.
const OPTION_DESC_SEP = " \u2014 ";

/** Mirrors `AcpState::MAX_SESSION_NOTICES`, so a chatty turn cannot grow the strip. */
const MAX_SESSION_NOTICES = 3;

// MCP forms send a machine token as the value; AskUserQuestion sends the label itself, so keep it bare.
function selectLabel(question: ElicitationQuestion, raw: string): string {
  const opt = question.options.find((o) => o.value === raw);
  if (!opt) return raw;
  return opt.label.startsWith(`${raw}${OPTION_DESC_SEP}`) ? raw : opt.label;
}

function renderAnswerValue(question: ElicitationQuestion, value: AnswerValue): string {
  if (typeof value === "boolean") return value ? "Yes" : "No";
  if (Array.isArray(value)) return value.map((v) => selectLabel(question, v)).join(", ");
  if (typeof value === "string") return selectLabel(question, value);
  return String(value);
}

/** Mirrors `summarize_answers` in src/acp/elicitations.rs so the optimistic row matches the server's. */
export function summarizeAnswers(elicitation: Elicitation, answers: Record<string, AnswerValue>): ElicitationAnswer[] {
  if (elicitation.mode === "url") return [];
  const out: ElicitationAnswer[] = [];
  for (const question of elicitation.questions) {
    if (question.other_for != null) continue;
    const value = answers[question.field_key];
    const picked = value === undefined ? undefined : renderAnswerValue(question, value);
    const other = otherText(question, elicitation.questions, (key) => answers[key]);
    const answer = other === undefined ? picked : picked ? `${picked}; Other: ${other}` : other;
    if (answer === undefined) continue;
    out.push({ question: question.title || question.field_key, answer });
  }
  return out;
}

/** Mirror of `StartupErrorDetail` in src/acp/state.rs. */
export type IncompatibleAgentDetail =
  | {
      kind: "incompatible_agent_version";
      package_name: string;
      installed: string;
      required: string;
      install_command: string;
      /** The daemon can `npm install -g` this agent itself. */
      auto_install: boolean;
    }
  | {
      kind: "missing_agent_info";
      expected_package: string;
      required?: string;
      install_command: string;
      auto_install: boolean;
    }
  | {
      kind: "mismatched_agent_name";
      expected: string;
      received: string;
      install_command: string;
      auto_install: boolean;
    }
  | {
      kind: "unparseable_agent_version";
      package_name: string;
      raw_version: string;
      required: string;
      install_command: string;
      auto_install: boolean;
    }
  | {
      kind: "unsupported_protocol_version";
      expected: string;
      received: string;
      /** Only for an adapter older than AoE's protocol; absent from an older Daemon. */
      install_command?: string | null;
    }
  | {
      kind: "invalid_proxy_hello";
      reason: string;
    };

/** Mirror of `IntegrationLostReason` in src/acp/state.rs. */
export type IntegrationLostReason =
  | { kind: "contract_violation"; detail: string }
  | { kind: "hold_overflow" }
  | { kind: "lease_overflow" }
  | { kind: "proxy_exited" };

export interface OperationErrorEvidence {
  source: "terminal_text" | "tmux_observation" | "local_prompt_result" | "runner_completion" | "transcript_recovery";
  operation: "prompt" | "context_reset" | "terminal_observation";
  runtime: RuntimeEvidence;
  origin?: "tmux_observation" | "acp_transport" | null;
  blocking_scope?: "operation" | "runtime" | null;
  retryable?: boolean | null;
  reported_code?: number | null;
  observed_at_ms: number;
  generation?: { terminal_lifecycle: number } | { acp_worker: number } | null;
}

export type RuntimeEvidence =
  | "unknown"
  | "pane_alive"
  | { pane_exited: { exit_code: number | null } }
  | "acp_transport_closed"
  | "acp_transport_ready";

/** Ephemeral server projection. `expected` is opaque selection, not native authority. */
export interface SessionRecovery {
  reason:
    | "operation_failed"
    | "channel_unavailable"
    | "probe_failed"
    | "identity_unattested"
    | "runtime_exited"
    | "observation_unknown";
  diagnostic: string;
  evidence: OperationErrorEvidence | null;
  runtime: RuntimeEvidence;
  work_in_progress: boolean;
  uncertainty: string | null;
  guidance: string;
  actions: RecoveryActions;
  expected: string;
  observe_expected: string | null;
}

export interface RecoveryActions {
  attach: boolean;
  retry_operation: boolean;
  restart_same: boolean;
  stop: boolean;
  fresh: boolean;
}

// One variant per Event::* in src/acp/state.rs, externally tagged.
export interface AcpConnectionUnavailability {
  source: "sdk" | "control" | "native" | "runner_record";
  cause:
    | "incoming_ended"
    | "read_failed"
    | "write_failed"
    | "protocol_ended"
    | "dispatch_failed"
    | "forward_pump_ended"
    | "stdout_eof"
    | "control_protocol_unknown"
    | "control_protocol_incompatible"
    | "ownership_unconfirmed";
  /** This daemon's local phase, not durable native establishment. */
  phase: "initializing" | "establishing" | "established";
}

export type AcpEvent =
  | { AcpConnectionUnavailable: AcpConnectionUnavailability }
  | { PlanRemoved: { plan_id: string } }
  | { PlanUpdated: { plan: Plan } }
  | {
      TodoListUpdated: {
        todos: Array<{ id: string; text: string; completed: boolean }>;
      };
    }
  | { SessionTitleSuggested: { title: string } }
  | { ToolCallStarted: { tool_call: ToolCall } }
  | {
      ToolCallCompleted: {
        tool_call_id: string;
        is_error: boolean;
        /** Final text from ACP `ToolCallUpdate.fields.content`; empty when none. */
        content: string;
        output?: ToolOutputBlock[];
        /** Server clock at completion, so durations survive replay. Absent on older events. */
        completed_at?: string;
        /** Synchronous launch of an async sub-agent whose real work never reports back on this stream. */
        async_subagent?: boolean;
        output_redacted?: boolean;
      };
    }
  | {
      /** Latest full content snapshot (a replacement, not an append). */
      ToolCallContent: { tool_call_id: string; content: string };
    }
  | {
      /** Late inputs/title for a started tool call; claude-agent-acp fills in the command here. */
      ToolCallUpdated: {
        tool_call_id: string;
        title: string | null;
        args_preview: string | null;
        /** The `prompt` argument in full when `args_preview` was cut. */
        prompt?: string | null;
        /** Re-stamped when the tool actually starts running, so durations exclude scheduling time. */
        started_at?: string | null;
        /** A non-empty list replaces the card's diffs; null leaves them untouched. */
        diffs?: DiffPreview[] | null;
        /** Adopted only while the call has no parent yet. */
        parent_tool_call_id?: string | null;
        tool_presentation?: ToolPresentation | null;
      };
    }
  | { ApprovalRequested: { approval: Approval } }
  | { ApprovalResolved: { nonce: string; decision: ApprovalDecision } }
  | { ElicitationRequested: { elicitation: Elicitation } }
  | {
      ElicitationResolved: {
        nonce: string;
        outcome: ElicitationOutcome;
        answers?: ElicitationAnswer[];
      };
    }
  | "SessionCleared"
  | "ConversationCompactionStarted"
  | "ConversationCompacted"
  | "ConversationCompactionFailed"
  | { ConversationCompactionSummary: { compaction_id: string; text: string } }
  | { DiffEmitted: { diff: DiffPreview } }
  | "ThinkingStarted"
  | "ThinkingEnded"
  | { RateLimit: { info: RateLimitInfo } }
  | { RateLimitAutoResumed: { resets_at: string; manual?: boolean } }
  | {
      SessionNotice: {
        severity: string;
        title: string;
        description?: string | null;
        key?: string | null;
      };
    }
  | { UsageUpdated: { usage: SessionUsage } }
  | { ModeChanged: { mode: SessionMode } }
  | {
      ModesAvailable: {
        current_mode_id: string;
        modes: Array<{ id: string; name: string; description?: string | null }>;
      };
    }
  | { CurrentModeChanged: { current_mode_id: string } }
  | { ModeSwitchFailed: { mode_id: string; reason: string } }
  | { AvailableCommandsUpdated: { commands: AvailableCommand[] } }
  /** `staged`: the daemon set only this option, for the next worker. No agent confirmed any. */
  | { ConfigOptionsUpdated: { options: ConfigOptionDescriptor[]; staged?: string } }
  | {
      ConfigOptionSwitchFailed: {
        config_id: string;
        value: string;
        reason: string;
      };
    }
  | { AuthStatusUpdated: { status: AuthStatus | null } }
  | { RawAgentUpdate: { payload: unknown } }
  | {
      BackgroundAgentLaunched: {
        agent_id: string;
        tool_call_id: string;
        description: string;
        prompt: string;
        model: string;
        workflow?: WorkflowRef | null;
        started_at: string;
      };
    }
  | {
      BackgroundAgentProgress: {
        agent_id: string;
        status: BackgroundAgentStatus;
        tool_count: number;
        tools?: BackgroundAgentTool[];
        last_tool?: string | null;
        last_text?: string | null;
        at: string;
      };
    }
  | {
      BackgroundAgentCompleted: {
        agent_id: string;
        status: BackgroundAgentStatus;
        tools?: BackgroundAgentTool[];
        result?: string | null;
        warning?: string | null;
        ended_at: string;
      };
    }
  | { SubagentUpdated: { subagent: SubagentRecord; at: string } }
  | { AgentMessageChunk: { text: string; message_id?: string } }
  | { AgentThoughtChunk: { text: string; message_id?: string } }
  | { CancelRequested: { escalates_at: string } }
  | { Stopped: { reason: string } }
  | { AgentStartupError: { message: string; cause?: StartupCause } }
  | { PromptRuntimeError: { message: string; evidence?: OperationErrorEvidence | null } }
  | { IncompatibleAgent: { detail: IncompatibleAgentDetail } }
  | { IntegrationLost: { reason: IntegrationLostReason } }
  | {
      UserPromptSent: {
        text: string;
        attachments?: PromptAttachmentRefWire[];
        /** Client-minted id echoed back so the optimistic row reconciles by id. */
        prompt_id?: string | null;
        /** Other queued rows folded into this turn (queue drain or send-now); each one's optimistic row is retired too. */
        merged_prompt_ids?: string[];
        /** Where the prompt entered AoE; absent or "unknown" must be treated as untrusted. */
        origin?: PromptOrigin;
      };
    }
  | {
      UserDiffCommentsPrompt: {
        intro: string;
        outro: string;
        isMultiRepo: boolean;
        comments: DiffComment[];
        assembledMarkdown: string;
      };
    }
  | {
      PromptCapabilities: {
        image: boolean;
        audio: boolean;
        embedded_context: boolean;
        /** Absent on older events; treat as false. */
        steering?: boolean;
      };
    }
  | { AcpSessionAssigned: { acp_session_id: string; connection_ready?: boolean | null } }
  | { SessionContextReset: { reason: string } }
  | { WakeupScheduled: { at: string; reason: string | null } }
  | { MonitorArmed: { description: string | null } }
  | { MonitorTaskStarted: { tool_call_id: string; task_id: string } }
  | {
      BackgroundTaskStarted: {
        task_id: string;
        tool_call_id?: string;
        description?: string | null;
        workflow?: { run_id: string; name: string; summary?: string | null } | null;
        started_at?: string | null;
      };
    }
  | {
      BackgroundTaskFinished: {
        task_id: string;
        /** Absent in older logs, read as completed. */
        status?: BackgroundTaskStatus | null;
        exit_code?: number | null;
        ended_at?: string | null;
      };
    }
  | { WorkflowRunStarted: { run_id: string; started_at?: string | null } }
  | { WorkflowRunProgress: { run_id: string; progress: WorkflowProgress } }
  | { WorkflowRunFinished: { run_id: string } }
  | { PromptRejected: { reason: string; text: string; attachments?: PromptAttachmentRefWire[] } }
  | { PromptHandoffFailed: FailedHandoff }
  | { AgentSwitched: { from: string; to: string; reason: string } }
  | { ConversationSummary: { text: string; summarized_until_seq: number } }
  | { TurnStarted: { generation: number; ordinal: number } };

export interface FailedHandoff {
  row_id: string;
  failure: PromptHandoffFailure;
}

/** Why a stored prompt has no confirmed handoff to the agent: it never got it, or may have acted on it. */
export interface PromptHandoffFailure {
  outcome: "refused" | "unknown";
  reason: string;
  /** The seq the prompt was stored at; a retry under the same id has its own. */
  attempt: number;
}

export interface PromptAttachmentRefWire {
  id: string;
  kind: PromptAttachmentKind;
  mime_type: string;
  name?: string;
  size: number;
}

export type PromptAttachmentKind = "image" | "audio" | "resource";

export interface PromptCapabilities {
  image: boolean;
  audio: boolean;
  embeddedContext: boolean;
  /** Re-emitted on every connect so it cannot go stale after a respawn. */
  steering: boolean;
}

export interface PromptAttachmentInput {
  kind: PromptAttachmentKind;
  mimeType: string;
  name?: string;
  /** Standard base64, no `data:` URL prefix. */
  dataB64: string;
}

/** `url` is the replay endpoint, or a local object URL for an unconfirmed optimistic row. */
export interface AcpAttachment {
  id: string;
  kind: PromptAttachmentKind;
  mimeType: string;
  name?: string;
  size: number;
  url: string;
}

export interface AcpFrame {
  session_id: string;
  seq: number;
  event: AcpEvent;
  clear_after_seq?: number;
}

/** Which auth identity the agent process resolved for itself. An interim
 *  upstream extension, so an unrecognised `kind` still renders from `label`. */
export type AuthStatusKind = "account" | "api_key" | "gateway" | "external" | "none" | "unknown";

export interface AuthStatus {
  kind: AuthStatusKind;
  /** Usable as a UI string on its own ("Claude Max", "Anthropic API key"). */
  label: string;
  detail?: string | null;
  account?: {
    email?: string | null;
    organization?: string | null;
    plan?: string | null;
  } | null;
}

/** Stateless comparison digest, never Native authority or a callback capability. */
export type EstablishmentRevision = readonly number[];

export interface EstablishmentRecovery {
  revision: EstablishmentRevision;
  action: "same" | "fresh";
}

type ReportedSwitchFailure = { config_id: string; value: string; reason: string; seq?: number };

/** Fields this client adopts from the daemon's folded `AcpState`. */
export interface ReducedState {
  agent: string;
  model: string | null;
  mode: SessionMode;
  current_plan: Plan | null;
  in_flight_tool: ToolCall | null;
  pending_approvals: Approval[];
  pending_elicitations: Elicitation[];
  thinking: { started_at: string } | null;
  rate_limit: RateLimitInfo | null;
  /** Canonical quota park projection; null/omitted means unknown, never confirmed absence. */
  rate_limit_park?: "none" | "armed" | "exhausted" | null;
  available_commands: AvailableCommand[];
  available_modes: Array<{
    id: string;
    name: string;
    description?: string | null;
  }>;
  current_mode_id: string | null;
  /** A cold field, absent while `unchanged` lists it. */
  config_options?: ConfigOptionDescriptor[];
  /** Absent means none is open. */
  config_option_switch_failed?: ReportedSwitchFailure & { earlier?: ReportedSwitchFailure[] };
  auth_status?: AuthStatus | null;
  turn_active: boolean;
  /** Seq of the live turn's `TurnStarted` event, the `if_turn_seq` of a conditional cancel or stop; absent when idle. */
  turn_seq?: number | null;
  cancelling: boolean;
  compacting: boolean;
  /** Absent on a daemon that predates session notices. */
  session_notices?: SessionNotice[];
  recovery?: SessionRecovery | null;
  /** Current daemons send null to clear; absence belongs to an older wire. */
  integration_lost?: IntegrationLostReason | null;
  connection_unavailable?: AcpConnectionUnavailability | null;
  connection_ready?: boolean | null;
  original_decision_nonces?: string[];
  /** Existing current WorkerDown queue/wake eligibility, not native health. */
  prompt_wake_eligible?: boolean | null;
  host_prompt_intent?: string | null;
  establishment_revision?: EstablishmentRevision | null;
  /** The current pending selection can be retried without replaying an uncertain request. */
  prepared_retry?: boolean;
  /** The current saved load can be retried using establishment_revision. */
  retry_same?: boolean;
  last_seq?: number;
  operation_error?: OperationErrorEvidence | null;
  /** Whether late progress belongs to a failed prompt, even without its terminal frame. */
  prompt_failed?: boolean;
  /** Background tasks, running and recently finished; omitted when there are none. */
  background_tasks?: {
    task_id: string;
    command: string;
    status: BackgroundTaskStatus;
    exit_code?: number | null;
    started_at?: string | null;
    ended_at?: string | null;
    workflow?: boolean;
  }[];
  /** Open `_meta.aoe` workflow runs; omitted when there are none. */
  lifecycle_runs?: { run_id: string; progress?: WorkflowProgress | null }[];
  /** The subagent roster, kept for children older than the replay tail. */
  subagents?: SubagentRecord[];
  /** Background agents, finished ones capped by the daemon; a cold field, so `unchanged` may omit it. */
  background_agents?: BackgroundAgentWire[];
  /** The session's workflow runs; omitted when there are none. */
  workflow_runs?: {
    task_id: string;
    tool_call_id: string;
    name: string;
    summary?: string | null;
    finished?: boolean;
    ended_at?: string | null;
  }[];
}

export interface InteractionError {
  message: string;
  target?: { kind: "approval" | "elicitation"; nonce: string };
  /** The prompt it is about: a label on that prompt's server row replaces it. */
  promptId?: string;
  /** The operation that raised it, so that operation clears only its own error. */
  owner?: string;
}

/**
 * A startup failure the daemon diagnosed; mirrors `StartupCause` in `src/acp/state.rs`. A login-required
 * cause carries the `command` and `profile` the banner hands to the login it starts. An adapter cause's
 * `repair` is the Daemon's `doctor --fix` line, which selects the adapter by a qualified selector.
 */
export type StartupCause =
  | { kind: "container_missing" }
  | { kind: "sandbox_login_required"; command?: string; profile?: string }
  | { kind: "sandbox_login_unsupported" }
  | { kind: "sandbox_config_unreadable"; path: string; repair?: string }
  | { kind: "adapter_setup_failed"; adapter: string; repair?: string }
  | { kind: "agent_cli_missing"; agent: string }
  | { kind: "adapter_unavailable"; adapter: string; reason: AdapterUnavailableReason; repair?: string }
  | { kind: "auth_required" };

/** Mirrors `AdapterUnavailable`; a newer Daemon's reason arrives as `unknown`. */
export type AdapterUnavailableReason =
  | "auto_install_off"
  | "not_in_adapters_dir"
  | "node_too_old"
  | "node_override_too_old"
  | "unknown";

const STARTUP_CAUSE_KINDS: ReadonlyArray<string> = [
  "container_missing",
  "sandbox_login_required",
  "sandbox_login_unsupported",
  "sandbox_config_unreadable",
  "adapter_setup_failed",
  "agent_cli_missing",
  "adapter_unavailable",
  "auth_required",
];

/** `error` of the 409 a launch held until the sandbox login exists answers with. */
export const SANDBOX_LOGIN_REQUIRED_CODE = "sandbox_login_required";

export interface AcpState {
  agent: string | null;
  model: string | null;
  mode: SessionMode;
  promptCapabilities: PromptCapabilities | null;
  plan: Plan | null;
  inFlightTool: ToolCall | null;
  pendingApprovals: Approval[];
  pendingElicitations: Elicitation[];
  /** Answered here but still in the daemon's pending list; see {@link applyReducedState}. */
  locallyResolved: string[];
  thinking: boolean;
  rateLimit: RateLimitInfo | null;
  sessionUsage: SessionUsage | null;
  /** Cost at the latest context boundary, subtracted from the agent's lifetime total. */
  usageBaseline: { cost: number } | null;
  /** Usage when the compaction reminder was dismissed, or null while armed. */
  compactionReminderDismissed: SessionUsage | null;
  activity: ActivityRow[];
  /** Unpersisted optimistic rows, removed when the server row with the same id arrives. */
  optimisticRows: ActivityRow[];
  /** Frames with `seq` at or below this are dropped, so replays are idempotent. */
  lastSeq: number;
  /** Reduced-state watermark for the settled turn and its failure fence. */
  turnProjectionSeq?: number;
  /** Highest seq a `reduced_state` snapshot covered; replayed frames at or below it are already in its `runs`. */
  subagentsSeq?: number;
  /** A current input receipt was observed for this connection. */
  sessionAssigned: boolean;
  /** This dashboard restarted a start still in progress; its own stop doesn't read as a stopped Worker. Not persisted. */
  restartInFlight: boolean;
  /** Advances at current readiness and other startup boundaries so late acknowledgements cannot affect a new start. */
  restartEpoch: number;
  /** Why a restart failed after its stop, which unmounts the startup line; the stopped banner shows it. Not persisted. */
  restartFailure: string | null;
  /** A startup line restart's replacement failed, which ends the prompts it carried as stopped. Cleared by a
   *  new prompt or restart. Not persisted. */
  restartFailedStart: boolean;
  /** The startup error a Retry is retrying, kept while it runs and on the error that ends it, so its banner
   *  can say whether the cause changed. Not persisted. */
  retriedError: string | null;
  /** Lowest loaded seq; older history pages load with `?before=<oldestSeq>`. */
  oldestSeq: number;
  lagged: boolean;
  startupError: string | null;
  integrationLost: IntegrationLostReason | null;
  /** The accepted diagnostic boundary, independent of native-input authority. */
  integrationLostSnapshotSeq: number | null;
  /** Why `startupError` happened, when the Daemon said; set and cleared with it. */
  startupCause: StartupCause | null;
  /** Error code from a refused dashboard Retry, not a Daemon startup event. */
  startupRefusalCode?: string;
  /** Counts the events that cleared the startup error; a late blocked launch from before one is stale. */
  startupRecoveries: number;
  /** `startupRecoveries` as each in-flight prompt was sent, for the refused-launch guard. */
  promptRecoveries: Record<string, number>;
  /** Adapter compatibility failure; shown as `AdapterCard` at the end of the transcript. */
  incompatibleAgent: IncompatibleAgentDetail | null;
  lastError: string | null;
  lastErrorEvidence: OperationErrorEvidence | null;
  recovery: SessionRecovery | null;
  /** Retained diagnostic only. Cache and disconnect never retain action authority. */
  recoveryNotice: SessionRecovery | null;
  recoverySnapshotSeq: number | null;
  connectionUnavailable: AcpConnectionUnavailability | null;
  /** Historical diagnostic, never permission to control a native runtime. */
  connectionUnavailableNotice: AcpConnectionUnavailability | null;
  connectionReady: boolean;
  /** Only a live daemon snapshot supplies current control authority, even at seq 0. */
  nativeSnapshotSeq: number | null;
  /** Live canonical per-request authority; never restored from history or cache. */
  originalDecisionNonces: string[];
  promptWakeEligible: boolean;
  /** Live actor-local cancellation identity; never restored from history or cache. */
  hostPromptIntent: string | null;
  establishmentRevision: EstablishmentRevision | null;
  /** Live daemon eligibility, never inferred from history. */
  preparedRetry: boolean;
  retrySame: boolean;
  interactionError: InteractionError | null;
  /** Queued rows shown again while their DELETE is unanswered; they are not editable until it settles. */
  unresolvedRemovals: string[];
  promptFailed: boolean;
  /** Derived from `serverTurnActive || inflightPromptIds.length > 0`; never written directly. */
  turnActive: boolean;
  /** The daemon's `turn_active`; only it knows whether a mid-turn prompt was steered into the running turn. */
  serverTurnActive: boolean;
  /** Turn context at the raw cursor, not the current daemon projection. Missing in old caches. */
  replayTurnActive?: boolean;
  /** Prompt ids POSTed but not yet echoed or failed; covers the POST-to-echo gap. */
  inflightPromptIds: string[];
  /** Monotonic prompt count; an echo of this client's own optimistic prompt counts once. */
  promptSeq: number;
  /** Empty until the agent reports modes; the picker then falls back to the built-in four. */
  availableModes: Array<{
    id: string;
    name: string;
    description?: string | null;
  }>;
  currentModeId: string | null;
  /** Null when the agent never reported, which renders as nothing rather than
   *  as logged out. */
  authStatus: AuthStatus | null;
  availableCommands: AvailableCommand[];
  /** Adapter rejected `session/set_mode` (commonly bypassPermissions without `ALLOW_BYPASS`). */
  modeSwitchFailed: { modeId: string; reason: string; at: string } | null;
  workerStopped: boolean;
  workerRestarting: boolean;
  /** The worker was reaped for inactivity; the next prompt POST wakes it without a reconnect. */
  workerIdleStopped: boolean;
  /** Canonical retry cap knowledge; null until a current quota projection confirms it. */
  rateLimitRetriesExhausted: boolean | null;
  /** Canonical park knowledge, including cap parks; null means unknown. */
  rateLimitParked: boolean | null;
  /** Prompts submitted while a turn was running; the head is dispatched on `Stopped`. */
  queuedPrompts: QueuedPrompt[];
  nextWakeupAt: string | null;
  nextWakeupReason: string | null;
  /** An armed `Monitor` has no fire time; cleared when the user takes over or the fired turn ends. */
  monitorArmed: boolean;
  /** A tool call started after `MonitorArmed`, so the next `Stopped` may clear the badge. */
  monitorWorkSeen: boolean;
  monitorDescription: string | null;
  cancelling: boolean;
  /** When the cancel watchdog will SIGTERM the worker. */
  cancelEscalatesAt: string | null;
  /** The adapter goes silent for minutes while compacting; keeps the stall watchdog from killing it. */
  compacting: boolean;
  /** Context was reset after a prompt; the user may opt in to a primer. */
  contextPrimerAvailable: { resetSeq: number; reason: string } | null;
  /** Prompts rejected because another `session/prompt` was in flight; rendered as Retry pills. */
  rejectedPrompts: RejectedPrompt[];
  /** The cancel watchdog fired and the wedged worker is restarting. */
  agentUnresponsive: boolean;
  lastAgentSwitch: {
    from: string;
    to: string;
    reason: string;
    at: string;
  } | null;
  configOptions: ConfigOptionDescriptor[];
  configOptionSwitchFailed: ConfigOptionSwitchFailure | null;
  /** `failureKey` of each refusal whose notice was dismissed, also when a replay closes and reopens it. */
  dismissedFailures: string[];
  /** A config option click awaiting the next snapshot; the picker keeps showing the confirmed value. */
  pendingConfigOption: { configId: string; value: string } | null;
  /** The adapter finished streaming but never sent `PromptResponse`; the runner is respawning. */
  agentOrphaned: boolean;
  /** Async sub-agents launched this session, oldest first. */
  backgroundAgents: BackgroundAgent[];
  /** Subagent roster from the ACP subagents RFD, one record per child session. */
  subagents: SubagentRecord[];
  /** Background tasks that are not sub-agents (backgrounded commands, workflow runs), running and recently finished, oldest first. */
  backgroundTasks: BackgroundTask[];
  /** Workflow runs by the `Workflow` tool call that launched them. */
  workflowRuns: Record<string, WorkflowRun>;
  /** Runs explicitly covered by the latest current daemon snapshot. */
  workflowSnapshotKeys?: string[];
  /** Open workflow runs reported through `_meta.aoe`, oldest first. */
  lifecycleRuns: LifecycleRun[];
  /** Agent-pushed advisories for the current turn, oldest first. */
  sessionNotices: SessionNotice[];
  /** Ids dismissed in this tab. Local, so it never clears another client. */
  dismissedNoticeIds: string[];
  /** Failed handoffs (`handoffKey`) whose label was dismissed in this browser. */
  dismissedLabels: string[];
  /** Failed handoffs received since this state was created. A page read before one was stored can arrive after it. */
  failedHandoffs: FailedHandoff[];
}

/** Progress an agent reports for a `_meta.aoe` workflow run. */
export interface WorkflowProgress {
  label?: string | null;
  completed?: number | null;
  total?: number | null;
}

/** An open workflow run reported through `_meta.aoe`, with its latest progress. */
export interface LifecycleRun {
  runId: string;
  progress: WorkflowProgress | null;
}

/** Wire mirror of the Rust `SessionNotice` (src/acp/state.rs). */
export interface SessionNotice {
  id: string;
  /** Raw ACP level; `info`, `warning` and `error` are the ones defined today. */
  severity: string;
  title: string;
  description?: string | null;
}

export type BackgroundAgentStatus =
  | "running"
  | "stalled"
  | "completed"
  | "stopped"
  | "detached"
  | "error"
  | "requires_action"
  | "unknown";

export type SubagentState = "running" | "requires_action" | "idle" | "unknown";

/** Wire mirror of the Rust `SubagentRecord` (src/acp/state.rs). */
export interface SubagentRecord {
  session_id: string;
  parent_session_id: string;
  parent_tool_call_id?: string | null;
  title?: string | null;
  description?: string | null;
  state: SubagentState;
  stop_reason?: string | null;
  /** The message an `error` stop carried. */
  error?: string | null;
  cancel_capable: boolean;
  model?: string | null;
  /** Launched in the background: its card stays open until it goes idle. */
  background?: boolean;
  /** Client-only: when the child last went idle, from the event's `at`; kept across metadata-only updates, absent on a cold load. */
  idle_since?: string;
  /** Number of runs: 1 is the first, each later idle -> active transition adds one. Daemon-published. */
  runs?: number;
}

export interface BackgroundAgentTool {
  /** The transcript's tool_use id; absent on events from before it was recorded. */
  id?: string;
  name: string;
  title?: string | null;
  /** Undefined while running. */
  ok?: boolean | null;
  /** Transcript timestamps; absent when the transcript line carried none. */
  started_at?: string | null;
  ended_at?: string | null;
}

/** The workflow run and phase a background sub-agent belongs to. */
export interface WorkflowRef {
  run_id: string;
  name: string;
  phase: string;
}

/** Mirrors the daemon's cap on finished background tasks kept per session. */
export const MAX_FINISHED_BACKGROUND_TASKS = 20;

export const BACKGROUND_TASK_STATUSES = ["running", "completed", "failed", "stopped", "killed"] as const;
export type BackgroundTaskStatus = (typeof BACKGROUND_TASK_STATUSES)[number];

export interface BackgroundTask {
  taskId: string;
  /** The Bash command, or the workflow's name. */
  command: string;
  status: BackgroundTaskStatus;
  exitCode: number | null;
  startedAt: string | null;
  endedAt: string | null;
  /** A workflow run's task, not a shell command. */
  workflow?: boolean;
}

/** Drops the oldest finished tasks beyond the cap, shells and workflows counted apart. */
function capFinishedTasks(tasks: BackgroundTask[]): BackgroundTask[] {
  const trim = (list: BackgroundTask[], workflow: boolean) => {
    const finished = (t: BackgroundTask) => !!t.workflow === workflow && t.status !== "running";
    let drop = list.filter(finished).length - MAX_FINISHED_BACKGROUND_TASKS;
    return drop > 0 ? list.filter((t) => !(finished(t) && drop-- > 0)) : list;
  };
  return trim(trim(tasks, false), true);
}

/** The shell commands among the tasks. */
export function shellTasks(tasks: BackgroundTask[]): BackgroundTask[] {
  return tasks.filter((t) => !t.workflow);
}

export interface WorkflowRun {
  /** The run's background task, live until the run ends. */
  taskId: string;
  name: string;
  summary: string | null;
  /** Set by its task's finish, or by a later start reusing the task id. */
  finished?: boolean;
  endedAt?: string | null;
}

/** Wire mirror of the Rust `BackgroundAgentRecord`; unset optionals are omitted. */
export interface BackgroundAgentWire {
  agent_id: string;
  tool_call_id: string;
  description: string;
  prompt: string;
  model: string;
  workflow?: WorkflowRef | null;
  status: BackgroundAgentStatus;
  started_at: string;
  ended_at?: string | null;
  tool_count?: number;
  tools?: BackgroundAgentTool[];
  last_tool?: string | null;
  last_text?: string | null;
  result?: string | null;
  warning?: string | null;
}

export interface BackgroundAgent {
  agentId: string;
  /** The parent `Task` (or `Workflow`) call that launched this agent. */
  toolCallId: string;
  workflow?: WorkflowRef | null;
  description: string;
  prompt: string;
  model: string;
  status: BackgroundAgentStatus;
  startedAt: string;
  endedAt: string | null;
  toolCount: number;
  tools: BackgroundAgentTool[];
  lastTool: string | null;
  lastText: string | null;
  result: string | null;
  warning: string | null;
  /** The error message its RFD child stopped with; never a completion warning. */
  error?: string | null;
}

export interface RejectedPrompt {
  id: string;
  text: string;
  reason: string;
  rejectedAt: string;
  /** Stored with the sent prompt; Retry reloads and resends them. */
  attachments?: AcpAttachment[];
}

export interface QueuedPrompt {
  id: string;
  text: string;
  queuedAt: string;
  held?: boolean;
  /** Server-side after enqueue; local rows keep base64 only for the thumbnail and are never persisted with it. */
  attachments?: PromptAttachmentInput[];
  /** Unconfirmed optimistic row, kept by a hydrate that races the enqueue POST. */
  pending?: boolean;
  /** An unconfirmed Clear paused automatic replay of this pending row. */
  clearPending?: boolean;
  /** An explicit edit to a pending row whose PATCH has not been confirmed. */
  pendingEdit?: true;
  /** Display only: this browser sends the row after an earlier message is answered. Never stored. */
  waiting?: boolean;
}

export interface ActivityRow {
  id: string;
  kind:
    | "tool_start"
    | "tool_complete"
    | "tool_error"
    | "tool_stopped"
    | "message"
    | "thinking"
    | "user_prompt"
    | "user_diff_comments"
    | "elicitation_answered"
    | "context_reset"
    | "notice"
    | "advisory"
    | "session_cleared"
    | "compacted"
    | "compaction_summary"
    | "summary";
  text: string;
  seq?: number;
  clearAfterSeq?: number;
  toolCallId?: string;
  tool?: ToolCall;
  /** Rendered as `DiffCommentsUserCard`; `text` holds the markdown fallback. */
  diffComments?: {
    intro: string;
    outro: string;
    isMultiRepo: boolean;
    comments: DiffComment[];
  };
  attachments?: AcpAttachment[];
  /** Plugin that sent a `user_prompt` row; unset when the user typed it. */
  originPlugin?: string;
  /** Session that sent a `user_prompt` row over MCP; unset when the user typed it. */
  originSession?: string;
  /** A `user_prompt` row the agent never got: on a server row the Daemon says so, else this browser's send failed. */
  notSent?: true;
  /** A server `user_prompt` row the agent may have acted on, says the Daemon. */
  outcomeUnknown?: true;
  /** On a server `user_prompt` row: the seq it was stored at. On a browser's Not sent row whose server row landed: the
   *  last seq its attempt can have. */
  promptSeq?: number;
  /** On a server row shown with this browser's Not sent label: that label's `promptSeq`, null when it has none. Shown
   *  rows only, never stored. */
  browserLabel?: number | null;
  /** On a server row whose Not sent label was dismissed. Shown rows only, never stored. */
  neverSent?: true;
  /** A `user_prompt` row whose send got no answer or a 5xx: the Daemon may still run it. Its server row replaces it if
   *  it does. */
  unconfirmed?: true;
  /** On a Not confirmed row: the receipt's message, raised once as the strip's error if the server row lands first.
   *  Memory only, never stored. */
  unconfirmedMessage?: string;
  /** On a labelled row: why, from the Daemon's record or the failed send (its status and trimmed detail). */
  sendFailure?: string;
  /** On an optimistic `user_prompt` row: the last server row when it was sent, null for an empty transcript, unset if
   *  no history had loaded. A labelled row shows right after it. */
  afterId?: string | null;
  /** On a labelled row read back after a reload: how many attachments it had, whose bytes are not kept. */
  attachmentsNotKept?: number;
  /** Other queued rows folded into this `user_prompt` row; their optimistic rows are retired with it. */
  mergedPromptIds?: string[];
  output?: ToolOutputBlock[];
  elicitationAnswers?: ElicitationAnswer[];
  asyncSubagent?: boolean;
  /** The agent withheld this call's output; `text` says so. */
  outputRedacted?: boolean;
  /** A `message` row that opens a new agent message, so its text starts a new paragraph. */
  messageStart?: boolean;
  /** On rows of a Turn no prompt opened: the seq that opened it. */
  unpromptedTurn?: number;
  /** From a conversation an import or a fork replayed: `at` is when it was loaded, not sent. */
  imported?: boolean;
  at: string; // ISO-8601
}

export type PromptOrigin = "dashboard" | "tui" | "cli" | "mcp" | "plugin" | "aoe" | "history" | "unknown";

/** Names the dashboard to the Daemon: the origin of a prompt, and whose theme a new session starts with. */
export const PROMPT_ORIGIN_HEADERS = { "X-Aoe-Prompt-Origin": "dashboard" };

/** Wire mirror of the Rust `TranscriptRow` (src/acp/transcript.rs). */
export interface TranscriptRow {
  id: string;
  seq?: number;
  clear_after_seq?: number;
  group_id: string;
  kind: ActivityRow["kind"];
  at: string;
  text: string;
  tool_call_id?: string;
  tool?: ToolCall;
  output?: ToolOutputBlock[];
  attachments?: PromptAttachmentRefWire[];
  origin_plugin?: string;
  origin_session?: string;
  merged_prompt_ids?: string[];
  prompt_seq?: number;
  handoff_failure?: PromptHandoffFailure;
  diff_comments?: {
    intro: string;
    outro: string;
    is_multi_repo: boolean;
    comments: DiffComment[];
  };
  elicitation_answers?: ElicitationAnswer[];
  async_subagent?: boolean;
  output_redacted?: boolean;
  message_start?: boolean;
  unprompted_turn?: number;
  imported?: boolean;
}

export type TranscriptDelta =
  | { Append: TranscriptRow }
  | { Patch: { id: string; row: TranscriptRow } }
  | { Remove: string };

/** Notices the daemon still reports and this tab has not dismissed. */
export function visibleSessionNotices(state: Pick<AcpState, "sessionNotices" | "dismissedNoticeIds">): SessionNotice[] {
  return state.sessionNotices.filter((n) => !state.dismissedNoticeIds.includes(n.id));
}

/** The web shows `notice` rows as banners driven by folded state, so it skips them here. */
export function webRendersServerRow(row: TranscriptRow): boolean {
  return row.kind !== "notice";
}

/** A sent prompt's attachment, served from the daemon's store. */
export function storedAttachment(a: PromptAttachmentRefWire, sessionId: string): AcpAttachment {
  return {
    id: a.id,
    kind: a.kind,
    mimeType: a.mime_type,
    name: a.name,
    size: a.size,
    url: `/api/sessions/${encodeURIComponent(sessionId)}/acp/attachments/${encodeURIComponent(a.id)}`,
  };
}

const handoffLabel = (failure: PromptHandoffFailure): Partial<ActivityRow> => ({
  [failure.outcome === "refused" ? "notSent" : "outcomeUnknown"]: true,
  sendFailure: failure.reason,
});

/** Names a server prompt row's attempt, so a retry under the same id is another one. */
export const handoffKey = (row: ActivityRow) => `${row.id}@${row.promptSeq}`;
/** Kept with the dismissed labels: an attempt put back into the message box, whose row the transcript drops. */
export const putBackKey = (row: ActivityRow) => `${handoffKey(row)}:put-back`;

export const isLabelled = (r: ActivityRow) => r.notSent === true || r.outcomeUnknown === true;

/** A browser's Not sent row once its server row landed. A log from before `PromptHandoffFailed` doesn't say that send
 *  failed, so the row stays to label it, until the Daemon does or stores a retry. */
export function landedNotSent(row: ActivityRow, server: ActivityRow, lastSeq: number): ActivityRow | null {
  if (!row.notSent || isLabelled(server)) return null;
  // A server row cached before the upgrade has no seq; its attempt is in the log read so far.
  if (row.promptSeq === undefined) return { ...row, promptSeq: server.promptSeq ?? lastSeq };
  return (server.promptSeq ?? 0) > row.promptSeq ? null : row;
}

/** Labels a held prompt whose failed handoff no row update brought: its row lay outside the replayed page. */
export function labelFailedHandoff(rows: ActivityRow[], { row_id, failure }: FailedHandoff): ActivityRow[] {
  const at = rows.findIndex((r) => r.id === row_id && r.promptSeq === failure.attempt && !isLabelled(r));
  return at === -1 ? rows : rows.with(at, { ...rows[at]!, ...handoffLabel(failure) });
}

export function transcriptRowToActivity(row: TranscriptRow, sessionId: string): ActivityRow {
  const tool: ToolCall | undefined = row.tool
    ? { ...row.tool, raw_name: row.tool.raw_name ?? row.tool.name }
    : undefined;
  const attachments =
    row.attachments && row.attachments.length > 0
      ? row.attachments.map((a) => storedAttachment(a, sessionId))
      : undefined;
  return {
    id: row.id,
    seq: row.seq,
    clearAfterSeq: row.clear_after_seq,
    kind: row.kind,
    text: row.text,
    at: row.at,
    ...(row.tool_call_id ? { toolCallId: row.tool_call_id } : {}),
    ...(tool ? { tool } : {}),
    ...(row.output && row.output.length > 0 ? { output: row.output } : {}),
    ...(attachments ? { attachments } : {}),
    ...(row.origin_plugin ? { originPlugin: row.origin_plugin } : {}),
    ...(row.origin_session ? { originSession: row.origin_session } : {}),
    ...(row.merged_prompt_ids && row.merged_prompt_ids.length > 0 ? { mergedPromptIds: row.merged_prompt_ids } : {}),
    ...(row.prompt_seq != null ? { promptSeq: row.prompt_seq } : {}),
    ...(row.handoff_failure ? handoffLabel(row.handoff_failure) : {}),
    ...(row.diff_comments
      ? {
          diffComments: {
            intro: row.diff_comments.intro,
            outro: row.diff_comments.outro,
            isMultiRepo: row.diff_comments.is_multi_repo,
            comments: row.diff_comments.comments,
          },
        }
      : {}),
    ...(row.elicitation_answers && row.elicitation_answers.length > 0
      ? { elicitationAnswers: row.elicitation_answers }
      : {}),
    ...(row.async_subagent ? { asyncSubagent: true } : {}),
    ...(row.output_redacted ? { outputRedacted: true } : {}),
    ...(row.message_start ? { messageStart: true } : {}),
    ...(row.unprompted_turn !== undefined ? { unpromptedTurn: row.unprompted_turn } : {}),
    ...(row.imported ? { imported: true } : {}),
  };
}

/** A page and the live updates can cross, so a prompt sent again under its id keeps its later attempt. */
const laterAttempt = (held: ActivityRow, row: ActivityRow) =>
  (held.promptSeq ?? 0) > (row.promptSeq ?? 0) ? held : row;

/** Update a row already present; a sparse `tool_start` folded on a later replay page must not clobber a richer one. */
function mergeServerRow(prev: ActivityRow, row: ActivityRow): ActivityRow {
  if (prev.kind === "tool_start" && row.kind === "tool_start" && prev.tool && row.tool) {
    const merged = mergeToolStart(prev.tool, row.tool);
    // Keep the earliest raw_name across a retitling merge for subagent classification.
    if (prev.tool.raw_name) merged.raw_name = prev.tool.raw_name;
    return {
      ...prev,
      tool: merged,
      text: merged.name,
      at: merged.started_at,
    };
  }
  return laterAttempt(prev, row);
}

/**
 * Put a placeholder start before each terminal row whose start is not held, as the server does for a completion
 * without one: a resume after a reset sends only the terminal of a tool whose start sat below the reset's rows.
 */
function withMissingStarts(rows: ActivityRow[], held: Map<string, number>): ActivityRow[] {
  const seen = new Set<string>();
  const out: ActivityRow[] = [];
  for (const row of rows) {
    const id = row.toolCallId;
    const startId = `start-${id}`;
    const terminal = row.kind === "tool_complete" || row.kind === "tool_error" || row.kind === "tool_stopped";
    if (id && terminal && !held.has(startId) && !seen.has(startId)) {
      seen.add(startId);
      out.push({
        id: startId,
        kind: "tool_start",
        text: "tool call",
        toolCallId: id,
        tool: { id, name: "tool call", kind: "other", args_preview: "", started_at: row.at },
        at: row.at,
      });
    }
    seen.add(row.id);
    out.push(row);
  }
  return out;
}

/** Merge server rows by id, appending unseen ones. */
export function mergeServerRows(existing: ActivityRow[], incoming: ActivityRow[]): ActivityRow[] {
  if (incoming.length === 0) return existing;
  const indexById = new Map<string, number>();
  existing.forEach((r, i) => indexById.set(r.id, i));
  incoming = withMissingStarts(incoming, indexById);
  let out = existing;
  const ensureCopy = () => {
    if (out === existing) out = existing.slice();
  };
  for (const row of incoming) {
    const idx = indexById.get(row.id);
    ensureCopy();
    if (idx === undefined) {
      indexById.set(row.id, out.length);
      out.push(row);
    } else {
      out[idx] = mergeServerRow(out[idx]!, row);
    }
  }
  return out;
}

/**
 * Merge a server-ordered snapshot by id. Unseen rows go right after the preceding snapshot row. Unseen rows
 * before the first present one are dropped: they are older than the loaded window, and `loadOlder` fetches them.
 * With no snapshot row present, everything is appended. `keepExisting` leaves matched rows untouched, for a
 * snapshot taken before the existing copies were read; such a snapshot with no row present adds nothing.
 */
export function mergeSnapshotRows(
  existing: ActivityRow[],
  snapshot: ActivityRow[],
  keepExisting = false,
): ActivityRow[] {
  if (snapshot.length === 0) return existing;
  const indexById = new Map<string, number>();
  existing.forEach((r, i) => indexById.set(r.id, i));
  snapshot = withMissingStarts(snapshot, indexById);
  const anyPresent = snapshot.some((r) => indexById.has(r.id));
  // A snapshot no newer than the held rows that shares none of them holds only older rows: `loadOlder` fetches those.
  if (keepExisting && !anyPresent && existing.length > 0) return existing;
  const out = existing.slice();
  const after = new Map<number, ActivityRow[]>();
  const tail: ActivityRow[] = [];
  let anchor: number | null = null;
  for (const row of snapshot) {
    const idx = indexById.get(row.id);
    if (idx === undefined) {
      if (!anyPresent) tail.push(row);
      else if (anchor !== null) (after.get(anchor) ?? after.set(anchor, []).get(anchor)!).push(row);
      continue;
    }
    if (!keepExisting) out[idx] = mergeServerRow(out[idx]!, row);
    anchor = idx;
  }
  const result: ActivityRow[] = [];
  out.forEach((r, i) => {
    result.push(r, ...(after.get(i) ?? []));
  });
  return result.concat(tail);
}

/** Replace (or append) the row with `row.id`, keeping the earliest `raw_name` on a `tool_start`. */
export function patchServerRow(existing: ActivityRow[], row: ActivityRow): ActivityRow[] {
  const idx = existing.findIndex((r) => r.id === row.id);
  if (idx === -1) return existing.concat(row);
  const prev = existing[idx]!;
  const next = existing.slice();
  if (prev.tool?.raw_name && row.tool && row.tool.raw_name !== prev.tool.raw_name) {
    next[idx] = { ...row, tool: { ...row.tool, raw_name: prev.tool.raw_name } };
  } else {
    next[idx] = laterAttempt(prev, row);
  }
  return next;
}

export function emptyAcpState(): AcpState {
  return {
    agent: null,
    model: null,
    mode: "Default",
    promptCapabilities: null,
    plan: null,
    inFlightTool: null,
    pendingApprovals: [],
    pendingElicitations: [],
    locallyResolved: [],
    thinking: false,
    rateLimit: null,
    sessionUsage: null,
    usageBaseline: null,
    compactionReminderDismissed: null,
    activity: [],
    optimisticRows: [],
    lastSeq: 0,
    sessionAssigned: false,
    restartInFlight: false,
    restartEpoch: 0,
    restartFailure: null,
    restartFailedStart: false,
    retriedError: null,
    oldestSeq: 0,
    lagged: false,
    incompatibleAgent: null,
    lastError: null,
    lastErrorEvidence: null,
    interactionError: null,
    unresolvedRemovals: [],
    promptFailed: false,
    turnActive: false,
    serverTurnActive: false,
    promptSeq: 0,
    availableModes: [],
    currentModeId: null,
    authStatus: null,
    availableCommands: [],
    workerStopped: false,
    workerRestarting: false,
    workerIdleStopped: false,
    queuedPrompts: [],
    nextWakeupAt: null,
    nextWakeupReason: null,
    monitorArmed: false,
    monitorWorkSeen: false,
    monitorDescription: null,
    cancelling: false,
    cancelEscalatesAt: null,
    compacting: false,
    contextPrimerAvailable: null,
    rejectedPrompts: [],
    agentUnresponsive: false,
    agentOrphaned: false,
    backgroundAgents: [],
    backgroundTasks: [],
    workflowRuns: {},
    lifecycleRuns: [],
    modeSwitchFailed: null,
    lastAgentSwitch: null,
    configOptions: [],
    configOptionSwitchFailed: null,
    dismissedFailures: [],
    pendingConfigOption: null,
    sessionNotices: [],
    dismissedNoticeIds: [],
    dismissedLabels: [],
    failedHandoffs: [],
    connectionUnavailableNotice: null,
    replayTurnActive: false,
    workflowSnapshotKeys: [],
    rateLimitRetriesExhausted: null,
    rateLimitParked: null,
    recovery: null,
    recoveryNotice: null,
    recoverySnapshotSeq: null,
    connectionUnavailable: null,
    connectionReady: false,
    nativeSnapshotSeq: null,
    originalDecisionNonces: [],
    promptWakeEligible: false,
    hostPromptIntent: null,
    establishmentRevision: null,
    preparedRetry: false,
    retrySame: false,
    inflightPromptIds: [],
    integrationLost: null,
    integrationLostSnapshotSeq: null,
    subagents: [],
    startupError: null,
    startupCause: null,
    startupRecoveries: 0,
    promptRecoveries: {},
  };
}

export function nativeInputAvailable(
  state: Pick<AcpState, "connectionReady" | "nativeSnapshotSeq" | "connectionUnavailable">,
): boolean {
  return (
    state.nativeSnapshotSeq != null &&
    Number.isFinite(state.nativeSnapshotSeq) &&
    state.connectionReady &&
    state.connectionUnavailable === null
  );
}

/** Original handshake decisions grant only their exact nonce, never native input. */
export function canDecideRequest(state: AcpState, nonce: string): boolean {
  return (
    state.connectionUnavailable === null &&
    (nativeInputAvailable(state) || state.originalDecisionNonces.includes(nonce))
  );
}

/** Managed wake/queue intents retain the existing governor. Generic Unknown
 *  grants neither a native write nor implicit wake permission. */
export function canSubmitPromptIntent(
  state: Pick<AcpState, "connectionReady" | "nativeSnapshotSeq" | "connectionUnavailable" | "promptWakeEligible">,
): boolean {
  return (
    state.nativeSnapshotSeq != null &&
    Number.isFinite(state.nativeSnapshotSeq) &&
    state.connectionUnavailable === null &&
    (nativeInputAvailable(state) || state.promptWakeEligible)
  );
}
/** A cache or a new socket dial is historical data, not a current native receipt. */
export function revokeNativeAuthority(state: AcpState): AcpState {
  if (
    state.recovery === null &&
    state.recoverySnapshotSeq === null &&
    !state.connectionReady &&
    !state.promptWakeEligible &&
    state.nativeSnapshotSeq == null &&
    !state.originalDecisionNonces?.length &&
    state.hostPromptIntent == null &&
    state.establishmentRevision == null &&
    !state.preparedRetry &&
    !state.retrySame &&
    state.connectionUnavailable === null &&
    state.rateLimitRetriesExhausted === null &&
    state.rateLimitParked === null
  )
    return state;
  return {
    ...state,
    recoveryNotice: state.recovery ?? state.recoveryNotice,
    recovery: null,
    recoverySnapshotSeq: null,
    connectionReady: false,
    nativeSnapshotSeq: null,
    originalDecisionNonces: [],
    promptWakeEligible: false,
    hostPromptIntent: null,
    establishmentRevision: null,
    preparedRetry: false,
    retrySame: false,
    connectionUnavailableNotice: state.connectionUnavailable ?? state.connectionUnavailableNotice,
    connectionUnavailable: null,
    rateLimitRetriesExhausted: null,
    rateLimitParked: null,
  };
}

/** Classify a raw prompt using its preceding raw turn, not a newer snapshot. */
function isSteeredContinuation(state: AcpState, precedingTurnActive: boolean): boolean {
  return precedingTurnActive && !!state.promptCapabilities?.steering;
}

const PROXY_DEGRADED_NOTICE_ID = "notice-proxy-degraded";
export const QUEUED_ATTACHMENTS_EXPIRED = "queued_attachments_expired";

function applyNewTurnResets(next: AcpState): void {
  next.startupError = null;
  next.startupCause = null;
  next.startupRefusalCode = undefined;
  if (!next.restartInFlight) next.retriedError = null;
  next.lastError = null;
  next.lastErrorEvidence = null;
  next.recovery = null;
  next.recoveryNotice = null;
  next.interactionError = null;
  // The cancel phase is server-owned; only the escalation deadline is ours.
  next.cancelEscalatesAt = null;
  next.workerStopped = false;
  next.workerRestarting = false;
  next.workerIdleStopped = false;
  // A later queued prompt may start before the user sees the expired one.
  if (next.rejectedPrompts.some((prompt) => prompt.reason !== QUEUED_ATTACHMENTS_EXPIRED)) {
    next.rejectedPrompts = next.rejectedPrompts.filter((prompt) => prompt.reason === QUEUED_ATTACHMENTS_EXPIRED);
  }
  next.agentUnresponsive = false;
  next.agentOrphaned = false;
  // A mid-wait user prompt is not the /loop wake; only clear once the wake time has passed.
  if (next.nextWakeupAt) {
    const wakeAt = new Date(next.nextWakeupAt).getTime();
    if (!Number.isNaN(wakeAt) && Date.now() >= wakeAt) {
      next.nextWakeupAt = null;
      next.nextWakeupReason = null;
    }
  }
  // A monitor never self-fires a prompt, so any prompt here is the user taking over.
  next.monitorArmed = false;
  next.monitorWorkSeen = false;
  next.monitorDescription = null;
  next.contextPrimerAvailable = null;
  // Advisories describe the turn they arrived in, except the degraded-proxy banner; the transcript keeps history.
  next.sessionNotices = next.sessionNotices.filter((n) => n.id === PROXY_DEGRADED_NOTICE_ID);
  next.dismissedNoticeIds = next.dismissedNoticeIds.filter((id) => id === PROXY_DEGRADED_NOTICE_ID);
}

/** Pure reducer. Drops frames whose seq is not above `state.lastSeq` so replays are idempotent. */
export function applyEvent(state: AcpState, frame: AcpFrame): AcpState {
  if (frame.seq <= state.lastSeq) {
    return state;
  }
  const covered = state.nativeSnapshotSeq != null && frame.seq <= state.nativeSnapshotSeq;
  const rawTurnActive = covered ? (state.replayTurnActive ?? state.serverTurnActive) : state.serverTurnActive;
  let rawState = state;
  let protectedRuns: Record<string, WorkflowRun> | undefined;
  if (
    covered &&
    typeof frame.event === "object" &&
    ("BackgroundTaskStarted" in frame.event || "BackgroundTaskFinished" in frame.event)
  ) {
    const current = new Set(state.workflowSnapshotKeys ?? []);
    const entries = Object.entries(state.workflowRuns);
    const protectedEntries = entries.filter(([key, run]) => current.has(key) || run.finished);
    const protectedKeys = new Set(protectedEntries.map(([key]) => key));
    protectedRuns = Object.fromEntries(protectedEntries);
    rawState = {
      ...state,
      workflowRuns: Object.fromEntries(entries.filter(([key]) => !protectedKeys.has(key))),
    };
  }
  const next = applyRawEvent(rawState, frame, rawTurnActive, covered);
  if (protectedRuns) next.workflowRuns = { ...next.workflowRuns, ...protectedRuns };
  next.replayTurnActive =
    typeof frame.event === "object" &&
    "AcpConnectionUnavailable" in frame.event &&
    frame.event.AcpConnectionUnavailable.source !== "runner_record"
      ? false
      : next.serverTurnActive;
  if (!covered) {
    if (frame.seq <= (state.turnProjectionSeq ?? 0)) {
      next.promptFailed = state.promptFailed;
      next.serverTurnActive = state.serverTurnActive;
      next.turnActive = deriveTurnActive(next);
    }
    return next;
  }

  // A header can arrive before its raw catch-up. Replay still owns fields absent
  // from ReducedState: config/results, usage/cost, capabilities, diagnostics,
  // wake/monitor/primer state and background-agent history.
  // Only the daemon-folded control projection wins over covered raw effects.
  next.agent = state.agent;
  next.model = state.model;
  next.mode = state.mode;
  next.plan = state.plan;
  next.inFlightTool = state.inFlightTool;
  next.pendingApprovals = state.pendingApprovals;
  next.pendingElicitations = state.pendingElicitations;
  next.locallyResolved = state.locallyResolved;
  next.thinking = state.thinking;
  next.rateLimit = state.rateLimit;
  next.rateLimitRetriesExhausted = state.rateLimitRetriesExhausted;
  next.rateLimitParked = state.rateLimitParked;
  next.availableCommands = state.availableCommands;
  next.availableModes = state.availableModes;
  next.currentModeId = state.currentModeId;
  next.configOptionSwitchFailed = state.configOptionSwitchFailed;
  next.authStatus = state.authStatus;
  next.lastErrorEvidence = state.lastErrorEvidence;
  next.recovery = state.recovery;
  next.recoveryNotice = state.recoveryNotice;
  next.recoverySnapshotSeq = state.recoverySnapshotSeq;
  if (state.recoverySnapshotSeq !== null) next.lastError = state.lastError;
  next.connectionReady = state.connectionReady;
  next.connectionUnavailable = state.connectionUnavailable;
  next.connectionUnavailableNotice = state.connectionUnavailable ?? next.connectionUnavailableNotice;
  next.nativeSnapshotSeq = state.nativeSnapshotSeq;
  next.hostPromptIntent = state.hostPromptIntent;
  next.establishmentRevision = state.establishmentRevision;
  next.preparedRetry = state.preparedRetry;
  next.retrySame = state.retrySame;
  next.promptFailed = state.promptFailed;
  next.originalDecisionNonces = state.originalDecisionNonces;
  next.promptWakeEligible = state.promptWakeEligible;
  next.serverTurnActive = state.serverTurnActive;
  next.cancelling = state.cancelling;
  next.compacting = state.compacting;
  next.sessionNotices = state.sessionNotices;
  next.backgroundTasks = state.backgroundTasks;
  next.lifecycleRuns = state.lifecycleRuns;
  // A stale stop cannot settle a newer local POST. Only its own unique echo can.
  const event = frame.event;
  const acknowledgedId = typeof event === "object" && "UserPromptSent" in event ? event.UserPromptSent.prompt_id : null;
  const acknowledgesOwnPrompt = !!acknowledgedId && state.inflightPromptIds.includes(acknowledgedId);
  if (typeof event !== "object" || !("UserPromptSent" in event)) next.inflightPromptIds = state.inflightPromptIds;
  next.turnActive = deriveTurnActive(next);
  const callbackResolution =
    typeof event === "object" && ("ApprovalResolved" in event || "ElicitationResolved" in event);
  // Raw callback resolutions settle only their unique matching nonce; unlike a
  // historical turn reset, that acknowledgement may clear its transient error.
  if (!acknowledgesOwnPrompt && !callbackResolution) next.interactionError = state.interactionError;
  // Live input or a fenced pending constructor heals old lifecycle chrome only.
  // Neither the comparison revision nor governed wake is Native input authority.
  if (
    nativeInputAvailable(state) ||
    state.connectionUnavailable ||
    (state.promptWakeEligible && state.establishmentRevision !== null)
  ) {
    next.workerStopped = state.workerStopped;
    next.workerRestarting = state.workerRestarting;
    next.workerIdleStopped = state.workerIdleStopped;
    next.agentUnresponsive = state.agentUnresponsive;
    next.agentOrphaned = state.agentOrphaned;
    next.incompatibleAgent = state.incompatibleAgent;
  }
  return next;
}

/** Raw history effects; callers fence snapshot-owned fields after folding. */
function applyRawEvent(state: AcpState, frame: AcpFrame, rawTurnActive: boolean, covered: boolean): AcpState {
  const next = {
    ...state,
    lastSeq: frame.seq,
    recovery: covered ? state.recovery : null,
    recoveryNotice: state.recovery ?? state.recoveryNotice,
    recoverySnapshotSeq: covered ? state.recoverySnapshotSeq : null,
    serverTurnActive: rawTurnActive,
    // A current loss cannot change whether an older raw prompt began a turn.
    connectionUnavailable: covered ? null : state.connectionUnavailable,
  };
  const event = frame.event;
  if (typeof event === "string") {
    // The agent reports lifetime cost, so each context boundary snapshots a baseline.
    if (event === "ThinkingStarted" && !next.connectionUnavailable && !next.promptFailed) {
      // Agent-initiated work still opens a turn, mirroring `AcpState::apply_event`.
      next.serverTurnActive = true;
      next.turnActive = true;
    }
    if (event === "ConversationCompacted" || event === "SessionCleared") {
      const priorUsage = state.sessionUsage?.cost?.amount ?? 0;
      const priorBaseline = state.usageBaseline?.cost ?? 0;
      next.usageBaseline = { cost: priorUsage + priorBaseline };
      next.sessionUsage = null;
    }
    if (event === "SessionCleared") {
      next.promptFailed = false;
      next.lastError = null;
      next.lastErrorEvidence = null;
      next.interactionError = null;
      next.lifecycleRuns = [];
    }
    return next;
  }
  if ("AgentThoughtChunk" in event) {
    // Same turn signal as `ThinkingStarted`.
    if (!next.promptFailed && !next.connectionUnavailable) {
      next.serverTurnActive = true;
      next.turnActive = true;
    }
    return next;
  }
  if ("ToolCallStarted" in event) {
    // A tool call after arming means the monitor fired.
    if (next.monitorArmed) {
      next.monitorWorkSeen = true;
    }
    return next;
  }
  if ("UsageUpdated" in event) {
    // Subtract the boundary baseline from the lifetime cost the agent reports.
    const incoming = event.UsageUpdated.usage;
    // Latch the largest window seen: upstream claude-agent-acp #596 flickers between 200k and 1M.
    const size = Math.max(incoming.size, next.sessionUsage?.size ?? 0);
    // Every boundary nulls sessionUsage, so a null previous snapshot re-arms the reminder.
    if (next.compactionReminderDismissed && next.sessionUsage === null) {
      next.compactionReminderDismissed = null;
    }
    if (next.usageBaseline && incoming.cost) {
      const rebasedAmount = Math.max(0, incoming.cost.amount - next.usageBaseline.cost);
      const rebasedCost = {
        amount: rebasedAmount,
        currency: incoming.cost.currency,
      };
      next.sessionUsage = {
        used: incoming.used,
        size,
        cost: rebasedCost,
      };
    } else {
      next.sessionUsage = { used: incoming.used, size, cost: incoming.cost };
    }
    return next;
  }
  if ("CurrentModeChanged" in event) {
    next.modeSwitchFailed = null;
    return next;
  }
  if ("SessionNotice" in event) {
    const notice = event.SessionNotice;
    // Matches the id the daemon mints, so a replayed frame cannot double up on
    // the same notice already adopted from a `reduced_state` snapshot. A keyed
    // notice replaces its earlier version in place.
    const id = notice.key ? `notice-${notice.key}` : `notice-${frame.seq}`;
    const entry = {
      id,
      severity: notice.severity,
      title: notice.title,
      description: notice.description ?? null,
    };
    if (next.sessionNotices.some((n) => n.id === id)) {
      next.sessionNotices = next.sessionNotices.map((n) => (n.id === id ? entry : n));
      return next;
    }
    // The degraded-proxy banner outlives the cap, like the daemon's reducer.
    const notices = [...next.sessionNotices, entry];
    while (notices.length > MAX_SESSION_NOTICES) {
      const oldest = notices.findIndex((n) => n.id !== PROXY_DEGRADED_NOTICE_ID);
      if (oldest < 0) break;
      notices.splice(oldest, 1);
    }
    next.sessionNotices = notices;
    return next;
  }
  if ("AuthStatusUpdated" in event) {
    next.authStatus = event.AuthStatusUpdated.status;
    return next;
  }
  if ("ModeSwitchFailed" in event) {
    next.modeSwitchFailed = {
      modeId: event.ModeSwitchFailed.mode_id,
      reason: event.ModeSwitchFailed.reason,
      at: new Date().toISOString(),
    };
    return next;
  }
  if ("ConfigOptionsUpdated" in event) {
    const { options, staged } = event.ConfigOptionsUpdated;
    // A model change moves the context window, so relearn it.
    const priorModel = next.configOptions.find((o) => o.category === "model")?.current_value;
    const nextModel = options.find((o) => o.category === "model")?.current_value;
    if (priorModel !== undefined && nextModel !== undefined && priorModel !== nextModel) {
      next.sessionUsage = null;
    }
    next.configOptions = options;
    // The snapshot is authoritative; rejections arrive via ConfigOptionSwitchFailed.
    next.pendingConfigOption = null;
    // A failed value that is now current closes its own failure only.
    next.configOptionSwitchFailed = joinFailures(
      openFailures(next.configOptionSwitchFailed).filter(
        (failure) =>
          !options.some(
            (opt) =>
              (staged === undefined || staged === opt.id) &&
              isAbout(failure, opt) &&
              opt.current_value === failure.value,
          ),
      ),
    );
    return next;
  }
  if ("ConfigOptionSwitchFailed" in event) {
    const { config_id: configId, value, reason } = event.ConfigOptionSwitchFailed;
    const option = next.configOptions.find((opt) => opt.id === configId);
    const known = openFailures(next.configOptionSwitchFailed);
    const others = known.filter((failure) => failure.configId !== configId && !(option && isAbout(failure, option)));
    const failure = { configId, value, reason, seq: frame.seq, at: new Date().toISOString() };
    // A replay must not show a dismissed one again.
    const dismissed = next.dismissedFailures.includes(failureKey(failure));
    next.configOptionSwitchFailed = joinFailures([{ ...failure, dismissed }, ...others]);
    next.pendingConfigOption = null;
    return next;
  }
  if ("Stopped" in event) {
    // A raw stop has no host-intent identity and may belong to prior history.
    // Only a canonical snapshot or management boundary revokes live comparison data.
    // Whether this `Stopped` ends the turn is the daemon's call (see closeTurn); the escalation deadline is ours.
    next.cancelEscalatesAt = null;
    closeTurn(next);
    if (next.monitorArmed && next.monitorWorkSeen) {
      next.monitorArmed = false;
      next.monitorWorkSeen = false;
      next.monitorDescription = null;
    }
    // Any stop other than the limit itself ends the rate-limit park.
    if (event.Stopped.reason !== "rate_limited" && event.Stopped.reason !== "rate_limit_exhausted_retries") {
      next.rateLimit = null;
    }
    next.promptFailed ||= event.Stopped.reason === "prompt_failed" || event.Stopped.reason === "prompt_rejected";
    // A restart stops its old Worker as `user_stopped`. Force-end before current native
    // readiness drops the turn, not the ongoing start.
    const stillStarting = !nativeInputAvailable(state);
    if (event.Stopped.reason !== "user_stopped" && !(event.Stopped.reason === "user_forced" && stillStarting)) {
      endRestart(next);
    }
    if (event.Stopped.reason === "user_stopped") {
      next.workerStopped = !state.restartInFlight;
      next.workerRestarting = false;
      next.agentUnresponsive = false;
      next.agentOrphaned = false;
    } else if (event.Stopped.reason === "restart_pending") {
      next.workerRestarting = true;
      next.workerStopped = false;
      next.agentUnresponsive = false;
      next.agentOrphaned = false;
    } else if (event.Stopped.reason === "agent_unresponsive") {
      next.workerRestarting = true;
      next.workerStopped = false;
      next.agentUnresponsive = true;
      next.agentOrphaned = false;
    } else if (event.Stopped.reason === "prompt_orphaned") {
      next.workerRestarting = true;
      next.workerStopped = false;
      next.agentUnresponsive = false;
      next.agentOrphaned = true;
    } else if (event.Stopped.reason === "idle_auto_stop") {
      next.workerIdleStopped = true;
      next.workerStopped = false;
      next.workerRestarting = false;
    }
    return next;
  }
  if ("IncompatibleAgent" in event) {
    next.incompatibleAgent = event.IncompatibleAgent.detail;
    next.agentUnresponsive = false;
    return next;
  }
  if ("IntegrationLost" in event) {
    if (state.integrationLostSnapshotSeq == null || frame.seq > state.integrationLostSnapshotSeq) {
      next.integrationLost = event.IntegrationLost.reason;
    }
    next.agentUnresponsive = false;
    closeTurn(next);
    return next;
  }
  if ("AgentStartupError" in event) {
    const cause = event.AgentStartupError.cause;
    // A kind from a newer Daemon reads as none, as an old client would see it.
    const diagnosed = cause && STARTUP_CAUSE_KINDS.includes(cause.kind) ? cause : null;
    if (covered && state.connectionReady && diagnosed && diagnosed.kind !== "auth_required") return next;
    next.hostPromptIntent = null;
    next.establishmentRevision = null;
    next.preparedRetry = false;
    next.retrySame = false;
    next.startupError = event.AgentStartupError.message;
    next.startupCause = diagnosed;
    next.startupRefusalCode = undefined;
    // Missing sign-in still compares Retry errors. Unreadable config can precede the Retry's HTTP error.
    const comparable = !diagnosed || diagnosed.kind === "auth_required";
    const retried =
      diagnosed?.kind === "sandbox_config_unreadable" || (state.restartInFlight && comparable)
        ? state.retriedError
        : null;
    endRestart(next);
    next.retriedError = retried;
    next.restartFailedStart = state.restartInFlight && state.retriedError === null;
    next.agentUnresponsive = false;
    closeTurn(next);
    return next;
  }
  if ("PromptRuntimeError" in event) {
    next.hostPromptIntent = null;
    next.establishmentRevision = null;
    next.preparedRetry = false;
    next.retrySame = false;
    next.lastError = event.PromptRuntimeError.message;
    next.lastErrorEvidence = event.PromptRuntimeError.evidence ?? null;
    closeTurn(next);
    return next;
  }
  if ("AcpConnectionUnavailable" in event) {
    next.originalDecisionNonces = [];
    next.connectionUnavailableNotice = event.AcpConnectionUnavailable;
    next.connectionReady = false;
    next.promptWakeEligible = false;
    next.hostPromptIntent = null;
    next.establishmentRevision = null;
    next.preparedRetry = false;
    next.retrySame = false;
    return next;
  }
  if ("ApprovalResolved" in event || "ElicitationResolved" in event) {
    const kind = "ApprovalResolved" in event ? "approval" : "elicitation";
    const nonce = "ApprovalResolved" in event ? event.ApprovalResolved.nonce : event.ElicitationResolved.nonce;
    next.originalDecisionNonces = state.originalDecisionNonces.filter((id) => id !== nonce);
    if (kind === "approval") {
      next.pendingApprovals = next.pendingApprovals.filter((card) => card.nonce !== nonce);
    } else {
      next.pendingElicitations = next.pendingElicitations.filter((card) => card.nonce !== nonce);
    }
    if (next.interactionError?.target?.kind === kind && next.interactionError.target.nonce === nonce) {
      next.interactionError = null;
    }
    return next;
  }
  if ("PromptCapabilities" in event) {
    const c = event.PromptCapabilities;
    next.promptCapabilities = {
      image: c.image,
      audio: c.audio,
      embeddedContext: c.embedded_context,
      steering: c.steering ?? false,
    };
    return next;
  }
  if ("UserPromptSent" in event) {
    next.restartFailedStart = false;
    next.promptFailed = false;
    next.lastError = null;
    next.lastErrorEvidence = null;
    // Opening the turn here keeps `turnActive` from flickering between settling the id and the `reduced_state` frame.
    const pid = event.UserPromptSent.prompt_id;
    const wasInflight = pid != null && pid.length > 0 && next.inflightPromptIds.includes(pid);
    const merged = event.UserPromptSent.merged_prompt_ids ?? [];
    if (wasInflight) {
      next.inflightPromptIds = next.inflightPromptIds.filter((id) => id !== pid);
    } else {
      next.promptSeq += 1;
    }
    if (merged.length > 0) {
      next.inflightPromptIds = next.inflightPromptIds.filter((id) => !merged.includes(id));
      next.optimisticRows = next.optimisticRows.filter((r) => !merged.includes(r.id));
    }
    next.serverTurnActive = !next.connectionUnavailable;
    next.turnActive = deriveTurnActive(next);
    if (!isSteeredContinuation(state, rawTurnActive)) {
      if (!covered || wasInflight) next.startupRecoveries += 1;
      applyNewTurnResets(next);
    }
    return next;
  }
  if ("UserDiffCommentsPrompt" in event) {
    next.promptFailed = false;
    next.lastError = null;
    next.lastErrorEvidence = null;
    next.promptSeq += 1;
    next.serverTurnActive = !next.connectionUnavailable;
    next.turnActive = deriveTurnActive(next);
    if (!isSteeredContinuation(state, rawTurnActive)) {
      if (!covered) next.startupRecoveries += 1;
      applyNewTurnResets(next);
    }
    return next;
  }
  if ("AcpSessionAssigned" in event) {
    // Session ids and replayed availability are history. Only a current daemon
    // projection may restore native controls or physical-worker chrome.
    return next;
  }
  if ("SessionContextReset" in event) {
    next.hostPromptIntent = null;
    next.establishmentRevision = null;
    next.preparedRetry = false;
    next.retrySame = false;
    next.lifecycleRuns = [];
    next.sessionUsage = null;
    next.usageBaseline = null;
    // A session/load failure before any prompt is expected; no primer to offer.
    if (state.promptSeq <= 0) {
      return next;
    }
    next.contextPrimerAvailable = {
      resetSeq: frame.seq,
      reason: event.SessionContextReset.reason || "Conversation context reset; agent transcript was unavailable.",
    };
    return next;
  }
  if ("WakeupScheduled" in event) {
    next.nextWakeupAt = event.WakeupScheduled.at;
    next.nextWakeupReason = event.WakeupScheduled.reason ?? null;
    return next;
  }
  if ("MonitorArmed" in event) {
    next.monitorArmed = true;
    next.monitorWorkSeen = false;
    next.monitorDescription = event.MonitorArmed.description ?? null;
    return next;
  }
  if ("CancelRequested" in event) {
    // The escalation deadline is not modelled server-side.
    next.cancelEscalatesAt = event.CancelRequested.escalates_at;
    return next;
  }
  if ("AgentSwitched" in event) {
    const { from, to, reason } = event.AgentSwitched;
    next.promptFailed = false;
    const now = new Date().toISOString();
    // What the new backend re-advertises is dropped server-side; client cost bookkeeping and banners stay here.
    next.sessionUsage = null;
    next.usageBaseline = null;
    next.startupError = null;
    next.startupCause = null;
    next.startupRefusalCode = undefined;
    next.lastError = null;
    next.lastErrorEvidence = null;
    next.interactionError = null;
    if (state.integrationLostSnapshotSeq == null || frame.seq > state.integrationLostSnapshotSeq) {
      next.integrationLost = null;
    }
    endRestart(next);
    next.lastAgentSwitch = { from, to, reason, at: now };
    // The switch emits Stopped { user_stopped } first; keep its banner hidden through the handshake.
    next.workerStopped = false;
    next.workerRestarting = false;
    next.agentUnresponsive = false;
    next.configOptions = [];
    next.configOptionSwitchFailed = null;
    next.pendingConfigOption = null;
    next.subagents = [];
    return next;
  }
  if ("PromptRejected" in event) {
    const attachments = event.PromptRejected.attachments?.map((a) => storedAttachment(a, frame.session_id));
    const entry: RejectedPrompt = {
      id: `rejected-${frame.seq}`,
      text: event.PromptRejected.text,
      reason: event.PromptRejected.reason,
      rejectedAt: new Date().toISOString(),
      ...(attachments?.length ? { attachments } : {}),
    };
    const REJECTED_PROMPTS_CAP = 5;
    next.rejectedPrompts = [...next.rejectedPrompts, entry].slice(-REJECTED_PROMPTS_CAP);
    if (entry.reason !== QUEUED_ATTACHMENTS_EXPIRED) closeTurn(next);
    return next;
  }
  if ("BackgroundAgentLaunched" in event) {
    const e = event.BackgroundAgentLaunched;
    const record: BackgroundAgent = {
      agentId: e.agent_id,
      toolCallId: e.tool_call_id,
      description: e.description,
      prompt: e.prompt,
      model: e.model,
      workflow: e.workflow ?? null,
      status: "running",
      startedAt: e.started_at,
      endedAt: null,
      toolCount: 0,
      tools: [],
      lastTool: null,
      lastText: null,
      result: null,
      warning: null,
    };
    // A child's snapshot may predate the launch event.
    const child = next.subagents.find((s) => s.parent_tool_call_id === e.tool_call_id);
    if (child) Object.assign(record, reconcileChild(record, child, e.started_at));
    // Idempotent on replay.
    const i = next.backgroundAgents.findIndex((a) => a.agentId === e.agent_id);
    next.backgroundAgents =
      i >= 0 ? next.backgroundAgents.map((a, idx) => (idx === i ? record : a)) : [...next.backgroundAgents, record];
    return next;
  }
  if ("BackgroundAgentProgress" in event) {
    const e = event.BackgroundAgentProgress;
    next.backgroundAgents = next.backgroundAgents.map((a) => {
      if (a.agentId !== e.agent_id) return a;
      // A terminal record never reopens to running. Also guarded on endedAt:
      // a terminal Stalled record (the tailer's own abort timeout) carries
      // endedAt too, and the status check alone would let a late Progress
      // reopen it, contradicting hasActiveBackgroundAgent's endedAt-keyed read.
      if (a.endedAt || ["completed", "stopped", "detached", "error"].includes(a.status)) return a;
      return {
        ...a,
        status: e.status,
        toolCount: e.tool_count,
        tools: e.tools && e.tools.length > 0 ? e.tools : a.tools,
        // A Progress never ends an agent; only the terminal
        // BackgroundAgentCompleted sets endedAt (#4001).
        endedAt: null,
        lastTool: e.last_tool ?? a.lastTool,
        lastText: e.last_text ?? a.lastText,
      };
    });
    return next;
  }
  if ("BackgroundAgentCompleted" in event) {
    const e = event.BackgroundAgentCompleted;
    next.backgroundAgents = next.backgroundAgents.map((a) =>
      a.agentId === e.agent_id
        ? {
            ...a,
            status: e.status,
            endedAt: e.ended_at,
            tools: e.tools && e.tools.length > 0 ? e.tools : a.tools,
            result: e.result ?? a.result,
            warning: e.warning ?? a.warning,
          }
        : a,
    );
    return next;
  }
  if ("SubagentUpdated" in event) {
    const { subagent, at } = event.SubagentUpdated;
    const parent = subagent.parent_tool_call_id;
    if (parent) {
      next.backgroundAgents = next.backgroundAgents.map((a) =>
        a.toolCallId === parent ? reconcileChild(a, subagent, at) : a,
      );
    }
    const i = next.subagents.findIndex((s) => s.session_id === subagent.session_id);
    const prev = next.subagents[i];
    const resumed =
      prev?.state === "idle" &&
      (subagent.state === "running" || subagent.state === "requires_action") &&
      frame.seq > (state.subagentsSeq ?? 0);
    const stamped: SubagentRecord = {
      ...subagent,
      idle_since: subagent.state === "idle" ? (prev?.state === "idle" ? prev.idle_since : at) : undefined,
      runs: prev ? (prev.runs ?? 1) + (resumed ? 1 : 0) : subagent.runs || 1,
    };
    next.subagents = i >= 0 ? next.subagents.map((s, idx) => (idx === i ? stamped : s)) : [...next.subagents, stamped];
    return next;
  }
  if ("BackgroundTaskStarted" in event) {
    const { task_id: id, tool_call_id: toolCallId, workflow, description, started_at } = event.BackgroundTaskStarted;
    next.backgroundTasks = [
      ...next.backgroundTasks.filter((t) => t.taskId !== id),
      {
        taskId: id,
        command: workflow?.name ?? description ?? "",
        status: "running",
        exitCode: null,
        startedAt: started_at ?? null,
        endedAt: null,
        ...(workflow && { workflow: true }),
      },
    ];
    next.workflowRuns = closeWorkflowRun(next.workflowRuns, id, null);
    if (workflow && toolCallId) {
      next.workflowRuns = {
        ...next.workflowRuns,
        [toolCallId]: {
          taskId: id,
          name: workflow.name,
          summary: workflow.summary ?? null,
        },
      };
    }
    return next;
  }
  if ("BackgroundTaskFinished" in event) {
    const { task_id: id, status, exit_code: exitCode, ended_at: endedAt } = event.BackgroundTaskFinished;
    const terminal = status && status !== "running" ? status : "completed";
    next.backgroundTasks = capFinishedTasks(
      next.backgroundTasks.map((t) =>
        t.taskId === id && t.status === "running"
          ? { ...t, status: terminal, exitCode: exitCode ?? null, endedAt: endedAt ?? null }
          : t,
      ),
    );
    next.workflowRuns = closeWorkflowRun(next.workflowRuns, id, endedAt ?? null);
    return next;
  }
  if ("WorkflowRunStarted" in event) {
    const { run_id: runId } = event.WorkflowRunStarted;
    if (!next.lifecycleRuns.some((r) => r.runId === runId)) {
      next.lifecycleRuns = [...next.lifecycleRuns, { runId, progress: null }];
    }
    return next;
  }
  if ("WorkflowRunProgress" in event) {
    const { run_id: runId, progress } = event.WorkflowRunProgress;
    next.lifecycleRuns = next.lifecycleRuns.some((r) => r.runId === runId)
      ? next.lifecycleRuns.map((r) => (r.runId === runId ? { ...r, progress } : r))
      : [...next.lifecycleRuns, { runId, progress }];
    return next;
  }
  if ("WorkflowRunFinished" in event) {
    const { run_id: runId } = event.WorkflowRunFinished;
    next.lifecycleRuns = next.lifecycleRuns.filter((r) => r.runId !== runId);
    return next;
  }
  // Remaining events carry no client control state.
  return next;
}

/** Fold a child's state; only a raw update's timestamp may supply a new end. */
function reconcileChild(a: BackgroundAgent, child: SubagentRecord, at?: string): BackgroundAgent {
  const status = subagentStatus(child);
  const error = child.error ?? null;
  const endedAt = at === undefined ? a.endedAt : child.state === "idle" ? (a.endedAt ?? at) : null;
  return a.status === status && a.endedAt === endedAt && a.error === error ? a : { ...a, status, error, endedAt };
}

/** The agent status a child's session state stands for. */
export function subagentStatus(child: SubagentRecord): BackgroundAgentStatus {
  if (child.state !== "idle") return child.state;
  return child.stop_reason === "error" ? "error" : child.stop_reason === "cancelled" ? "stopped" : "completed";
}

/** Task ids can be reused, so only the run still open on `taskId` is closed. */
function closeWorkflowRun(
  runs: Record<string, WorkflowRun>,
  taskId: string,
  endedAt: string | null,
): Record<string, WorkflowRun> {
  const key = Object.keys(runs).find((k) => runs[k]!.taskId === taskId && !runs[k]!.finished);
  return key ? { ...runs, [key]: { ...runs[key]!, finished: true, endedAt } } : runs;
}

function endRestart(next: AcpState): void {
  next.restartInFlight = false;
  next.restartEpoch += 1;
  next.restartFailure = null;
  next.retriedError = null;
}

/** Fold a self-contained run of frames from an empty state, e.g. an older history page. */
export function reduceFrames(frames: AcpFrame[]): AcpState {
  return frames.reduce(applyEvent, emptyAcpState());
}

/**
 * A snapshot at or past `lastSeq` refreshes held records, which may have missed frames after a lag; an older one
 * (a replay already folded past it) only adds records we lack. Local-only records always stay.
 */
function mergeSubagents(
  held: SubagentRecord[],
  snapshot: SubagentRecord[],
  snapshotIsNewer: boolean,
): SubagentRecord[] {
  const fromSnapshot = new Map(snapshot.map((r) => [r.session_id, r]));
  const heldIds = new Set(held.map((r) => r.session_id));
  return [
    ...held.map((r) => {
      const fresh = snapshotIsNewer ? fromSnapshot.get(r.session_id) : undefined;
      if (!fresh) return r;
      // The idle stamp comes from an event time the snapshot lacks, so it holds only while the state agrees.
      // Runs only grow, so a seen resume survives a snapshot that predates it.
      const idle_since = fresh.state === r.state ? r.idle_since : undefined;
      return { ...fresh, idle_since, runs: Math.max(r.runs ?? 0, fresh.runs ?? 0) || undefined };
    }),
    ...snapshot.filter((r) => !heldIds.has(r.session_id)),
  ];
}

/**
 * The daemon's list is the authority, so records it capped away drop out. A snapshot older than the frames
 * folded keeps held records, which may be newer, and only adds the ones we lack. The daemon never sends the
 * web-only `error`, so it comes from the child's RFD record or the held one.
 */
function adoptBackgroundAgents(
  held: BackgroundAgent[],
  wire: BackgroundAgentWire[],
  subagents: SubagentRecord[],
  snapshotIsNewer: boolean,
): BackgroundAgent[] {
  const heldById = new Map(held.map((a) => [a.agentId, a]));
  const adopted = wire.map((w): BackgroundAgent => {
    const local = heldById.get(w.agent_id);
    const child = subagents.find((s) => s.parent_tool_call_id === w.tool_call_id);
    return {
      agentId: w.agent_id,
      toolCallId: w.tool_call_id,
      workflow: w.workflow ?? null,
      description: w.description,
      prompt: w.prompt,
      model: w.model,
      status: w.status,
      startedAt: w.started_at,
      endedAt: w.ended_at ?? null,
      toolCount: w.tool_count ?? 0,
      tools: w.tools ?? [],
      lastTool: w.last_tool ?? null,
      lastText: w.last_text ?? null,
      result: w.result ?? null,
      warning: w.warning ?? null,
      error: child ? (child.error ?? null) : (local?.error ?? null),
    };
  });
  if (snapshotIsNewer) return adopted;
  const heldIds = new Set(held.map((a) => a.agentId));
  return [...held, ...adopted.filter((a) => !heldIds.has(a.agentId))];
}

// A roster refresh can change a held card's status without supplying a new event time.
function refreshHeldAgents(held: BackgroundAgent[], children?: SubagentRecord[]): BackgroundAgent[] {
  if (!children?.length || !held.length) return held;
  let next = held;
  for (const child of children) {
    if (!child.parent_tool_call_id) continue;
    const index = held.findIndex((agent) => agent.toolCallId === child.parent_tool_call_id);
    if (index < 0) continue;
    const agent = next[index]!;
    const updated = reconcileChild(agent, child);
    if (updated === agent) continue;
    if (next === held) next = held.slice();
    next[index] = updated;
  }
  return next;
}

/** Adopt the daemon's folded control state. Leaves `lastSeq` to the raw frames that dedupe replays. */
export function applyReducedState(
  state: AcpState,
  reduced: ReducedState,
  unchanged: string[] = [],
  snapshotSeq?: number,
): AcpState {
  const authoritative = snapshotSeq != null && Number.isFinite(snapshotSeq) && snapshotSeq >= 0;
  if (authoritative && snapshotSeq < Math.max(state.lastSeq, state.nativeSnapshotSeq ?? 0)) return state;
  if (!authoritative && state.nativeSnapshotSeq != null) return state;
  const connectionUnavailable = authoritative ? (reduced.connection_unavailable ?? null) : null;
  const connectionReady = authoritative && reduced.connection_ready === true && connectionUnavailable === null;
  // Omitted cold fields arrive as empty defaults; adopting them would blank the pickers.
  const holds = (field: string) => unchanged.includes(field);
  const stillPending = new Set<string>([
    ...reduced.pending_approvals.map((a) => a.nonce),
    ...reduced.pending_elicitations.map((e) => e.nonce),
  ]);
  const locallyResolved = state.locallyResolved.filter((nonce) => stillPending.has(nonce));
  const resolved = new Set(locallyResolved);
  const seq = snapshotSeq;
  const snapshotIsNewer = seq === undefined || seq >= state.lastSeq;
  const adoptTurn = snapshotIsNewer && (seq === undefined || seq >= (state.turnProjectionSeq ?? 0));
  const serverTurnActive = adoptTurn ? reduced.turn_active : state.serverTurnActive;
  const target = state.interactionError?.target;
  const targetPending =
    target?.kind === "approval"
      ? reduced.pending_approvals.some(({ nonce }) => nonce === target.nonce)
      : target?.kind === "elicitation"
        ? reduced.pending_elicitations.some(({ nonce }) => nonce === target.nonce)
        : true;
  const subagents = mergeSubagents(state.subagents, reduced.subagents ?? [], snapshotIsNewer);
  const next: AcpState = {
    ...state,
    replayTurnActive: state.replayTurnActive ?? state.serverTurnActive,
    agent: reduced.agent,
    model: reduced.model,
    mode: reduced.mode,
    plan: reduced.current_plan,
    inFlightTool: reduced.in_flight_tool,
    pendingApprovals: reduced.pending_approvals.filter((a) => !resolved.has(a.nonce)),
    pendingElicitations: reduced.pending_elicitations.filter((e) => !resolved.has(e.nonce)).map(withElicitationMode),
    thinking: reduced.thinking != null,
    rateLimit: reduced.rate_limit,
    lastErrorEvidence: snapshotIsNewer ? (reduced.operation_error ?? null) : state.lastErrorEvidence,
    promptFailed: adoptTurn ? (reduced.prompt_failed ?? state.promptFailed) : state.promptFailed,
    turnProjectionSeq:
      adoptTurn && reduced.prompt_failed !== undefined && seq !== undefined ? seq : state.turnProjectionSeq,
    interactionError: adoptTurn && !targetPending ? null : state.interactionError,
    rateLimitParked: authoritative && reduced.rate_limit_park != null ? reduced.rate_limit_park !== "none" : null,
    rateLimitRetriesExhausted:
      authoritative && reduced.rate_limit_park != null ? reduced.rate_limit_park === "exhausted" : null,
    lastError:
      authoritative && reduced.recovery !== undefined ? (reduced.recovery?.diagnostic ?? null) : state.lastError,
    recoverySnapshotSeq: authoritative && reduced.recovery !== undefined ? snapshotSeq : null,
    recovery: authoritative ? (reduced.recovery ?? null) : null,
    recoveryNotice:
      authoritative && reduced.recovery !== undefined
        ? reduced.recovery
        : (reduced.recovery ?? state.recovery ?? state.recoveryNotice),
    connectionUnavailable,
    connectionUnavailableNotice: connectionUnavailable ?? state.connectionUnavailableNotice,
    connectionReady,
    ...(connectionReady && state.startupCause?.kind === "container_missing"
      ? { startupError: null, startupCause: null }
      : {}),
    nativeSnapshotSeq: authoritative ? snapshotSeq : null,
    originalDecisionNonces:
      authoritative && connectionUnavailable === null ? [...(reduced.original_decision_nonces ?? [])] : [],
    promptWakeEligible: authoritative && reduced.prompt_wake_eligible === true && connectionUnavailable === null,
    hostPromptIntent:
      authoritative && connectionUnavailable === null && typeof reduced.host_prompt_intent === "string"
        ? reduced.host_prompt_intent
        : null,
    establishmentRevision: authoritative
      ? holds("establishment_revision")
        ? state.establishmentRevision
        : (reduced.establishment_revision ?? null)
      : null,
    preparedRetry: authoritative && reduced.prepared_retry === true,
    retrySame: authoritative && reduced.retry_same === true,
    availableCommands: holds("available_commands") ? state.availableCommands : reduced.available_commands,
    availableModes: holds("available_modes") ? state.availableModes : reduced.available_modes,
    currentModeId: reduced.current_mode_id,
    configOptions: reduced.config_options ?? state.configOptions,
    configOptionSwitchFailed: snapshotIsNewer
      ? adoptFailures(state, reduced.config_option_switch_failed)
      : state.configOptionSwitchFailed,
    authStatus: reduced.auth_status ?? null,
    // A false frame cannot suppress a prompt whose POST is still unacknowledged.
    serverTurnActive,
    turnActive: deriveTurnActive({
      serverTurnActive,
      inflightPromptIds: state.inflightPromptIds,
      connectionUnavailable,
    }),
    cancelling: reduced.cancelling,
    compacting: reduced.compacting,
    // The daemon's list is authoritative: a cold open whose replay window
    // starts after the notice would otherwise miss it, while the TUI shows it.
    sessionNotices: reduced.session_notices ?? [],
    // Likewise authoritative: a task that started before the replay window
    // has no start event here, yet the session is still busy.
    backgroundTasks: restoreBackgroundTasks(
      state.backgroundTasks,
      reduced.background_tasks ?? [],
      seq !== undefined && seq < state.lastSeq,
    ),
    workflowRuns: restoreWorkflowRuns(state.workflowRuns, reduced.workflow_runs ?? []),
    workflowSnapshotKeys: reduced.workflow_runs?.map((run) => run.tool_call_id) ?? [],
    lifecycleRuns: (reduced.lifecycle_runs ?? []).map((r) => ({ runId: r.run_id, progress: r.progress ?? null })),
    subagents,
    backgroundAgents: holds("background_agents")
      ? refreshHeldAgents(state.backgroundAgents, reduced.subagents)
      : adoptBackgroundAgents(state.backgroundAgents, reduced.background_agents ?? [], subagents, snapshotIsNewer),
    subagentsSeq: seq === undefined ? state.subagentsSeq : Math.max(state.subagentsSeq ?? 0, seq),
    locallyResolved,
  };
  // A current projection can restore a loss outside replay or explicitly clear it.
  // Older daemons omit the field and leave raw diagnostics in charge.
  if (
    authoritative &&
    reduced.integration_lost !== undefined &&
    (state.integrationLostSnapshotSeq == null || snapshotSeq >= state.integrationLostSnapshotSeq)
  ) {
    next.integrationLost = reduced.integration_lost;
    next.integrationLostSnapshotSeq = snapshotSeq;
  }
  if (authoritative && next.promptWakeEligible && next.establishmentRevision !== null) {
    // The same fenced observation still has a pending actor, not a retired worker.
    next.workerStopped = false;
  }
  if (connectionReady) {
    if (!state.connectionReady) {
      // Only a current ready projection can confirm that a failed launch recovered.
      next.startupRecoveries += 1;
      if (next.startupCause?.kind !== "auth_required") {
        next.startupError = null;
        next.startupCause = null;
        next.startupRefusalCode = undefined;
      }
    }
    next.sessionAssigned = true;
    endRestart(next);
    next.workerStopped = false;
    next.workerRestarting = false;
    next.workerIdleStopped = false;
    next.agentUnresponsive = false;
    next.agentOrphaned = false;
    next.incompatibleAgent = null;
  }
  if (next.connectionUnavailable) closeUnavailableConnection(next);
  return next;
}

/** A snapshot older than a finish already applied must not reopen the task.
 *  A reused task id has a different start time, so it still replaces the run.
 *  Two absent start times match only when the snapshot is `stale`. */
function restoreBackgroundTasks(
  local: BackgroundTask[],
  records: NonNullable<ReducedState["background_tasks"]>,
  stale: boolean,
): BackgroundTask[] {
  return records.map((r) => {
    const startedAt = r.started_at ?? null;
    const status = r.status;
    const done = local.find(
      (t) =>
        t.taskId === r.task_id && t.status !== "running" && t.startedAt === startedAt && (startedAt !== null || stale),
    );
    if (done && status === "running") return done;
    return {
      taskId: r.task_id,
      command: r.command,
      status,
      exitCode: r.exit_code ?? null,
      startedAt,
      endedAt: r.ended_at ?? null,
      ...(r.workflow && { workflow: true }),
    };
  });
}

/** The replay window can miss a run's launch or finish. Adopts runs it
 *  lacks and finishes it missed, never reopening a run it closed. */
function restoreWorkflowRuns(
  runs: Record<string, WorkflowRun>,
  records: NonNullable<ReducedState["workflow_runs"]>,
): Record<string, WorkflowRun> {
  let next = runs;
  for (const record of records) {
    const local = runs[record.tool_call_id];
    if (local && (local.finished || !record.finished)) continue;
    next = next === runs ? { ...runs } : next;
    next[record.tool_call_id] = {
      ...local,
      taskId: record.task_id,
      name: record.name,
      summary: local?.summary ?? record.summary ?? null,
      ...(record.finished && {
        finished: true,
        endedAt: record.ended_at ?? null,
      }),
    };
  }
  return next;
}

/** Merge a duplicate `ToolCallStarted`: a sparse permission start must not clobber a real one. */
function mergeToolStart(prev: ToolCall, incoming: ToolCall): ToolCall {
  const startedAt =
    !prev.started_at ||
    (incoming.started_at.length > 0 && Date.parse(incoming.started_at) > Date.parse(prev.started_at))
      ? incoming.started_at
      : prev.started_at;

  return {
    ...prev,
    ...incoming,
    name: incoming.name.length > 0 ? incoming.name : prev.name,
    raw_name: incoming.raw_name && incoming.raw_name.length > 0 ? incoming.raw_name : prev.raw_name,
    kind: incoming.kind && incoming.kind !== "other" ? incoming.kind : prev.kind,
    args_preview: incoming.args_preview.trim().length > 0 ? incoming.args_preview : prev.args_preview,
    started_at: startedAt,
    diffs: incoming.diffs && incoming.diffs.length > 0 ? incoming.diffs : prev.diffs,
    parent_tool_call_id: incoming.parent_tool_call_id ?? prev.parent_tool_call_id,
    memory_recall: incoming.memory_recall ?? prev.memory_recall,
    tool_presentation: mergeToolPresentation(incoming.tool_presentation, prev.tool_presentation),
  };
}

/**
 * Prepend an older page, merging a `tool_start` split across the page seam into the tail's synthesized placeholder.
 * A row the tail already has stays there, with its later attempt: a prompt sent again under its id is in both pages.
 */
export function mergePrependedActivity(olderRows: ActivityRow[], tailRows: ActivityRow[]): ActivityRow[] {
  const startIndexById = new Map<string, number>();
  tailRows.forEach((row, i) => {
    if (row.kind === "tool_start" && row.toolCallId) startIndexById.set(row.toolCallId, i);
  });
  const held = new Map(tailRows.map((row, i) => [row.id, i]));
  let tail = tailRows;
  const prepended: ActivityRow[] = [];
  for (const row of olderRows) {
    const idx = row.kind === "tool_start" && row.toolCallId ? startIndexById.get(row.toolCallId) : undefined;
    if (idx === undefined) {
      const at = held.get(row.id);
      if (at === undefined) prepended.push(row);
      else if ((row.promptSeq ?? 0) > (tail[at]!.promptSeq ?? 0)) tail = tail.with(at, row);
      continue;
    }
    const existing = tail[idx];
    if (existing && existing.kind === "tool_start" && existing.tool && row.tool) {
      const merged = mergeToolStart(existing.tool, row.tool);
      // The placeholder carried the completion time, which would zero the duration.
      if (row.tool.started_at) merged.started_at = row.tool.started_at;
      tail = tail.slice();
      tail[idx] = {
        ...existing,
        tool: merged,
        text: merged.name,
        at: merged.started_at,
      };
    }
  }
  return prepended.concat(tail);
}

/** Optimistic `elicitation_answered` row, dropped when the server's same-id row lands. */
export function appendElicitationAnswerRow(
  rows: ActivityRow[],
  nonce: string,
  answers: ElicitationAnswer[],
): ActivityRow[] {
  const id = `elicitation-${nonce}`;
  if (answers.length === 0 || rows.some((r) => r.id === id)) return rows;
  return rows.concat({
    id,
    kind: "elicitation_answered",
    text: answers.map((a) => `${a.question}: ${a.answer}`).join("\n"),
    elicitationAnswers: answers,
    at: new Date().toISOString(),
  });
}

/** Mid-turn steering can complete several prompts with one event, so prompt counters cannot derive this. */
export function deriveTurnActive(
  state: Pick<AcpState, "serverTurnActive" | "inflightPromptIds"> & Partial<Pick<AcpState, "connectionUnavailable">>,
): boolean {
  if (state.connectionUnavailable) {
    // Refused management does not finish observed native work. Optimistic
    // local intent alone still cannot establish a turn under that refusal.
    return state.connectionUnavailable.source === "runner_record" && state.serverTurnActive;
  }
  return state.serverTurnActive || state.inflightPromptIds.length > 0;
}

/** Outstanding background sub-agent (async Task), task, or running RFD child.
 *  Agents are keyed on `endedAt` rather than status, since a stalled agent's own
 *  terminal completion counts as done. */
export function hasActiveBackgroundAgent(
  state: Pick<AcpState, "backgroundAgents" | "backgroundTasks" | "lifecycleRuns" | "subagents">,
): boolean {
  return (
    state.backgroundTasks.some((t) => t.status === "running") ||
    state.lifecycleRuns.length > 0 ||
    state.backgroundAgents.some((a) => a.endedAt === null) ||
    state.subagents.some((s) => s.state === "running" || s.state === "requires_action")
  );
}

/** Display-only busy signal for the runtime spinner. Distinct from `turnActive`,
 *  which tracks only the main turn because send-vs-queue composer gating reads it. */
export function isVisiblyBusy(
  state: Pick<AcpState, "turnActive" | "backgroundAgents" | "backgroundTasks" | "lifecycleRuns" | "subagents">,
): boolean {
  return state.turnActive || hasActiveBackgroundAgent(state);
}

/** Mirror the daemon's turn-close edges; `GET /acp/replay` serves raw events without `reduced_state`. */
function closeTurn(next: AcpState): void {
  next.serverTurnActive = false;
  next.turnActive = deriveTurnActive(next);
}

function closeUnavailableConnection(next: AcpState): void {
  next.hostPromptIntent = null;
  // A refused management attachment grants no controls, but does not prove
  // that the retained native turn, tool or callbacks ended.
  if (next.connectionUnavailable?.source === "runner_record") return;
  next.serverTurnActive = false;
  next.turnActive = false;
  next.thinking = false;
  next.cancelling = false;
  next.cancelEscalatesAt = null;
  next.compacting = false;
  next.inFlightTool = null;
  next.pendingApprovals = [];
  next.pendingElicitations = [];
  next.locallyResolved = [];
  next.pendingConfigOption = null;
  next.interactionError = null;
  if (next.monitorArmed && next.monitorWorkSeen) {
    next.monitorArmed = false;
    next.monitorWorkSeen = false;
    next.monitorDescription = null;
  }
}

/** Whether to show the compaction reminder. Needs an advertised `compact` command and a reported window; `used > size` counts as due. */
export function isCompactionReminderDue(
  state: Pick<AcpState, "sessionUsage" | "compacting" | "compactionReminderDismissed" | "availableCommands">,
  prefs: { compactionReminder: boolean; compactionReminderPercent: number },
): boolean {
  if (!prefs.compactionReminder) return false;
  if (state.compacting || state.compactionReminderDismissed) return false;
  const usage = state.sessionUsage;
  if (!usage || !Number.isFinite(usage.used) || !Number.isFinite(usage.size) || usage.size <= 0) {
    return false;
  }
  if (!state.availableCommands.some((c) => c.name === "compact")) return false;
  return (usage.used / usage.size) * 100 >= prefs.compactionReminderPercent;
}

/** Backfill turn state and newer fields on a localStorage entry persisted by an older client. */
export function normaliseTurnState(
  state: AcpState & {
    oldestSeq?: number;
    serverTurnActive?: boolean;
    promptSeq?: number;
    rejectedPrompts?: RejectedPrompt[];
    agentUnresponsive?: boolean;
    agentOrphaned?: boolean;
    usageBaseline?: { cost: number } | null;
    configOptions?: ConfigOptionDescriptor[];
    configOptionSwitchFailed?: ConfigOptionSwitchFailure | null;
    dismissedFailures?: string[];
    pendingConfigOption?: { configId: string; value: string } | null;
    compactionReminderDismissed?: SessionUsage | null;
    sessionNotices?: SessionNotice[];
    dismissedNoticeIds?: string[];
    connectionUnavailable?: AcpConnectionUnavailability | null;
    connectionUnavailableNotice?: AcpConnectionUnavailability | null;
    connectionReady?: boolean;
    nativeSnapshotSeq?: number | null;
    promptWakeEligible?: boolean;
    integrationLost?: IntegrationLostReason | null;
    integrationLostSnapshotSeq?: number | null;
  },
): AcpState {
  const serverTurnActive =
    typeof state.serverTurnActive === "boolean" ? state.serverTurnActive : state.turnActive === true;
  const promptSeq =
    typeof state.promptSeq === "number" && Number.isFinite(state.promptSeq)
      ? Math.max(0, Math.floor(state.promptSeq))
      : (state.activity ?? []).filter((r) => r.kind === "user_prompt").length;
  const rejectedPrompts = Array.isArray(state.rejectedPrompts) ? state.rejectedPrompts : [];
  const agentUnresponsive = typeof state.agentUnresponsive === "boolean" ? state.agentUnresponsive : false;
  const agentOrphaned = typeof state.agentOrphaned === "boolean" ? state.agentOrphaned : false;
  const usageBaseline = state.usageBaseline === undefined ? null : state.usageBaseline;
  const configOptions = Array.isArray(state.configOptions) ? state.configOptions : [];
  const configOptionSwitchFailed = state.configOptionSwitchFailed === undefined ? null : state.configOptionSwitchFailed;
  const pendingConfigOption = state.pendingConfigOption === undefined ? null : state.pendingConfigOption;
  const compactionReminderDismissed =
    state.compactionReminderDismissed === undefined ? null : state.compactionReminderDismissed;
  const sessionNotices = Array.isArray(state.sessionNotices) ? state.sessionNotices : [];
  // Dismissals the server no longer reports are dropped, so the list cannot
  // grow across a long session.
  const dismissedNoticeIds = (Array.isArray(state.dismissedNoticeIds) ? state.dismissedNoticeIds : []).filter((id) =>
    sessionNotices.some((n) => n.id === id),
  );
  const oldestSeq =
    typeof state.oldestSeq === "number" && Number.isFinite(state.oldestSeq)
      ? Math.max(0, Math.floor(state.oldestSeq))
      : 0;
  const next: AcpState = {
    ...state,
    // Pages read after a reload have these failures.
    failedHandoffs: [],
    recovery: null,
    recoveryNotice: state.recovery ?? state.recoveryNotice ?? null,
    recoverySnapshotSeq: null,
    connectionUnavailable: state.connectionUnavailable ?? null,
    connectionUnavailableNotice: state.connectionUnavailableNotice ?? state.connectionUnavailable ?? null,
    connectionReady: state.connectionReady === true,
    nativeSnapshotSeq: typeof state.nativeSnapshotSeq === "number" ? state.nativeSnapshotSeq : null,
    originalDecisionNonces: [],
    hostPromptIntent: null,
    establishmentRevision: null,
    preparedRetry: false,
    retrySame: false,
    promptWakeEligible: state.promptWakeEligible === true,
    turnActive: serverTurnActive,
    oldestSeq,
    integrationLost: state.integrationLost ?? null,
    integrationLostSnapshotSeq:
      typeof state.integrationLostSnapshotSeq === "number" &&
      Number.isFinite(state.integrationLostSnapshotSeq) &&
      state.integrationLostSnapshotSeq >= 0
        ? state.integrationLostSnapshotSeq
        : null,
    rejectedPrompts,
    agentUnresponsive,
    agentOrphaned,
    usageBaseline,
    configOptions,
    configOptionSwitchFailed,
    dismissedFailures: state.dismissedFailures ?? [],
    pendingConfigOption,
    compactionReminderDismissed,
    sessionNotices,
    dismissedNoticeIds,
    serverTurnActive,
    promptSeq,
    inflightPromptIds: [],
  };
  if (next.connectionUnavailable) closeUnavailableConnection(next);
  return next;
}
