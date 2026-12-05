import type { AcpEvent } from "../acpTypes";

// The `AcpEvent` discriminants. The build typechecks this record, so a union member added or
// removed without updating it fails `tsc -b`, and the corpus test then demands a row for it.
export type AcpEventTag = AcpEvent extends infer E
  ? E extends string
    ? E
    : E extends object
      ? keyof E & string
      : never
  : never;

export const ACP_EVENT_TAGS: Record<AcpEventTag, true> = {
  PlanUpdated: true,
  PlanRemoved: true,
  TodoListUpdated: true,
  SessionTitleSuggested: true,
  ToolCallStarted: true,
  ToolCallCompleted: true,
  ToolCallContent: true,
  ToolCallUpdated: true,
  ApprovalRequested: true,
  ApprovalResolved: true,
  ElicitationRequested: true,
  ElicitationResolved: true,
  DiffEmitted: true,
  ThinkingStarted: true,
  ThinkingEnded: true,
  RateLimit: true,
  SessionNotice: true,
  RateLimitAutoResumed: true,
  UsageUpdated: true,
  ModeChanged: true,
  ModesAvailable: true,
  CurrentModeChanged: true,
  ModeSwitchFailed: true,
  AvailableCommandsUpdated: true,
  ConfigOptionsUpdated: true,
  ConfigOptionSwitchFailed: true,
  AuthStatusUpdated: true,
  RawAgentUpdate: true,
  BackgroundAgentLaunched: true,
  BackgroundAgentProgress: true,
  BackgroundAgentCompleted: true,
  SubagentUpdated: true,
  BackgroundTaskStarted: true,
  BackgroundTaskFinished: true,
  PromptRuntimeError: true,
  AgentMessageChunk: true,
  AgentThoughtChunk: true,
  CancelRequested: true,
  Stopped: true,
  AgentStartupError: true,
  IncompatibleAgent: true,
  IntegrationLost: true,
  UserPromptSent: true,
  PromptCapabilities: true,
  UserDiffCommentsPrompt: true,
  PromptRejected: true,
  AcpSessionAssigned: true,
  SessionContextReset: true,
  WakeupScheduled: true,
  MonitorArmed: true,
  SessionCleared: true,
  ConversationCompactionStarted: true,
  ConversationCompacted: true,
  ConversationCompactionFailed: true,
  ConversationCompactionSummary: true,
  AgentSwitched: true,
  ConversationSummary: true,
  WorkflowRunStarted: true,
  WorkflowRunProgress: true,
  WorkflowRunFinished: true,
};
