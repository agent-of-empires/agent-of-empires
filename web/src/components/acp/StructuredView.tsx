// Structured view conversation surface. assistant-ui renders the thread shell;
// state lives in AcpRuntime and is only fed to assistant-ui, never owned by it.

import { useCallback, useEffect, useMemo, useState } from "react";
import { ThreadPrimitive } from "@assistant-ui/react";
import { ChevronDown } from "lucide-react";

import { useIsCoarsePointer } from "../../hooks/useIsCoarsePointer";
import { useIsWideViewport } from "../../hooks/useIsWideViewport";
import { useMobileKeyboard } from "../../hooks/useMobileKeyboard";
import { useWebSettings } from "../../hooks/useWebSettings";
import type { SessionStopAttempt } from "../../hooks/useSessions";
import { lastClearIndex } from "../../lib/acpHistoryWindow";
import {
  canDecideRequest,
  canSubmitPromptIntent,
  nativeInputAvailable,
  visibleSessionNotices,
  type ElicitationResolution,
} from "../../lib/acpTypes";
import { requestComposerPrefill } from "../../lib/composerPrefill";
import { useAgentDisplayNames } from "../../lib/agentDisplayName";
import { connectionRetriesExhausted, isNewSessionStarting, notRunningCopy } from "./startupWait";
import { AgentProfileProvider, useAgentProfile } from "../../lib/agentProfileContext";
import type { AgentProfile } from "../../lib/agentProfile";
import { queuedReason } from "./queuedReason";
import { conversationFontSizeRem } from "../../lib/conversationFontSize";
import type { FileRef, FileRefSession } from "../../lib/fileRef";
import { openTranscript } from "../../lib/sendFailure";
import { ChromeCollapseHandle, CollapsibleRegion } from "../CollapsibleChrome";
import { AcpFileRefContext } from "./AcpFileRefContext";
import { AcpRuntime, type AcpContext } from "./AcpRuntime";
import type {
  AccessRequest,
  McpAccessChoice,
  PendingApprovalSummary,
  PluginPrompt,
  PoolExhausted,
} from "../../lib/types";
import type { RuntimeCursor, SessionMutation } from "../../lib/api";
import { AccessRequestCard } from "./AccessRequestCard";
import { PluginPromptCard } from "./PluginPromptCard";
import { ApprovalCard } from "./ApprovalCard";
import { PaneApprovals } from "./PaneApprovals";
import { AskUserQuestionCard } from "./AskUserQuestionCard";
import { UrlElicitationCard } from "./UrlElicitationCard";
import { AttentionChime } from "./AttentionChime";
import { BackgroundAgentsContext } from "./backgroundAgentsContext";
import { CompactionReminderBanner } from "./CompactionReminderBanner";
import { Composer } from "./Composer";
import { ScheduledPromptRows } from "./ScheduledPrompts";
import { useScheduledPrompts } from "./useScheduledPrompts";
import { ContextPrimerBanner } from "./ContextPrimerBanner";
import { PlanStrip } from "./PlanStrip";
import { ModeSwitchFailedNotice, QueuedPromptsStrip, RejectedPromptsStrip, SessionNoticesStrip } from "./PromptStrips";
import { ContainerGoneCard, type NewSessionLike } from "./ContainerGoneCard";
import { SessionBanners } from "./SessionBanners";
import { PromptBlockedNote } from "../PromptBlockedNote";
import { composerBlockedReason, containerGoneRemedy } from "./containerGone";
import { sessionState, type SessionState } from "./sessionState";
import { OfflineCard, StartFailedLine, StoppedCard } from "./StateCard";
import { useSandboxRequired } from "../../hooks/useSandboxRequired";
import { useRespawnSession } from "../../hooks/useRespawnSession";
import { SandboxImageBuildingContext, SessionTitleContext } from "../dialogHooks";
import { pickWorkerStoppedVariant } from "./workerStoppedBanner";
import { useServerDown } from "../../lib/connectionState";
import type { RecreateContainer } from "../sidebar/sessionActionTargets";
import { ConfigOptionSwitchFailedNotice } from "./SessionConfigControls";
import { AdapterCard } from "./AdapterCard";
import { adapterFix } from "./adapterProtocol";
import { focusAfterCard } from "./cardFocus";
import { SystemNotices } from "./SystemNotices";
import { TRANSCRIPT_COLUMN } from "./transcriptColumn";
import { DismissLabelledPromptContext, PutBackLabelledPromptContext } from "./dismissLabelledPrompt";
import { AssistantMessage, SendResultStatus, UserMessage } from "./ThreadMessages";
import { NeedsYouBar } from "./NeedsYouBar";
import { PROMPT_BAR_CLEARANCE, PromptBar } from "./PromptBar";
import { UsageLimitSection } from "./UsageLimitBanner";
import { ToolExpansionProvider } from "./ToolExpansion";
import { ToolDensityToggle, ToolDisplayModeProvider, useToolDensityPref } from "./ToolDisplayMode";
import { unansweredPromptId } from "./signInSteps";
import { useTranscriptScroll } from "./useTranscriptScroll";
import { WorkingSpinner } from "./WorkingSpinner";
import type { ShellMode } from "../PairedTerminal";

type WorkerState = "absent" | "resuming" | "running" | "stopping";

interface Props {
  sessionId: string;
  readOnly?: boolean;
  /** False for a retained view that is hidden or covered: no keyboard reservation. */
  active?: boolean;
  /** False for a non-selected retained view: no chime. Stays true while the stack is covered. */
  selected?: boolean;
  /** `SessionResponse.acp_worker_state`, polled. */
  acpWorkerState: WorkerState;
  /** Whether rate-limit auto-resume is on for this session's profile. */
  rateLimitAutoResume?: boolean;
  /** `SessionResponse.rate_limit_failover_to`: the account the daemon is moving this limited session to. */
  rateLimitFailoverTo?: string;
  /** `SessionResponse.hidden`: a hidden session's requests do not chime. */
  hidden?: boolean;
  /** `SessionResponse.rate_limit_pool_exhausted`: set while no other account is free. */
  rateLimitPoolExhausted?: PoolExhausted;
  /** `SessionResponse.access_request`: what the session asked its user for. */
  accessRequest?: AccessRequest;
  /** Title of the session `accessRequest` links to. */
  accessPeerTitle?: string;
  /** The aoe tools reach of the session `accessRequest` links to or adopts. */
  accessPeerLevel?: McpAccessChoice;
  /** `SessionResponse.plugin_prompts`: what plugin tools asked the session's user. */
  pluginPrompts?: PluginPrompt[];
  /** Title of a listed session, for sessions a plugin prompt names. */
  sessionTitle?: (id: string) => string | undefined;
  /** Applies a session the Daemon returned for an answer given here. */
  onSessionMutation?: (mutation: SessionMutation) => void;
  /** The profile's Structured view settings; null where Settings can't be edited. */
  settingsHref?: string | null;
  /** The profile's Agent defaults row; null where Settings can't be edited. */
  agentDefaultsHref?: string | null;
  /** Opens a Settings link in the app. */
  onOpenSettings?: (href: string) => void;
  /** Session `tool` registry key. */
  tool: string | null | undefined;
  /** The session's `agent_profile`; the default profile when an older daemon omits it. */
  agentProfile?: AgentProfile;
  /** Resolved ACP agent key; the switch-agent modal's fallback before any `AgentSwitched`. */
  acpAgent: string | null;
  /** `hasStartedBefore(session)`. */
  startedBefore?: boolean;
  /** Durable Stop from a cursor-fenced server row, not the sidebar's optimistic status. */
  sessionStopped?: boolean;
  sessionGeneration?: number;
  sessionCursor?: RuntimeCursor;
  sessionRuntimeEpoch?: string | null;
  sessionStopAttempt?: SessionStopAttempt;
  acpProvider: string | null;
  /** Start this Session, for a queued row's "Start and send". */
  onStartSession?: () => void;
  archivedAt: string | null;
  snoozedUntil: string | null;
  queuedCount?: number;
  /** Trashed sessions are read-only: no composer or queue strips. */
  trashedAt: string | null;
  /** Restore the trashed workspace; resolves false on failure. */
  onRestore?: () => Promise<boolean> | void;
  onOpenFileRef?: (ref: FileRef) => void;
  fileRefSession?: FileRefSession | null;
  isSandboxed?: boolean;
  /** Whether the dashboard may recreate the container, and the title the dialog names. */
  recreateContainer: RecreateContainer;
  sandboxImageBuilding?: boolean;
  onOpenAgentsPane?: (agentId?: string) => void;
  /** The server is read-only, so the session cannot be interrupted. */
  serverReadOnly?: boolean;
  /** Opens the switch-view confirmation; omitted on a read-only server. */
  onSwitchToTerminal?: () => void;
  /**
   * A pane runtime whose plugin feeds the transcript: cards and history without the worker's
   * chrome. The Daemon queues every prompt to a pane, so there is no composer to draw here.
   */
  feedOnly?: boolean;
  /**
   * A pane Session's approval, which the Daemon publishes on the row and answers
   * through the agent's plugin. A pane has no control stream, so only its own fed
   * surface draws the card; a worker's row carries the same list for the cards the
   * stream answers.
   */
  paneApprovals?: PendingApprovalSummary[];
  /** Shows this Session's paired shell; omitted where the terminal can't be used. */
  onOpenTerminal?: (mode: ShellMode) => void;
  /** Whether the server lets the dashboard restart the Agent. */
  canRestartAgent?: boolean;
  /** Opens the wizard for a Session like this one; omitted on a read-only server. */
  newSessionLike?: NewSessionLike;
  /** `SessionResponse.initial_prompt_error`: why the initial prompt was not sent. */
  initialPromptError?: string | null;
  initialPromptErrorCode?: string | null;
}

const STARTER_PROMPTS = [
  "Explain this codebase",
  "Find recent changes worth reviewing",
  "What does the build pipeline do?",
];

export function StructuredView(props: Props) {
  const {
    sessionId,
    acpWorkerState,
    agentProfile,
    archivedAt,
    snoozedUntil,
    queuedCount,
    onOpenFileRef,
    fileRefSession,
  } = props;
  const inView = props.active ?? true;
  useEffect(() => (inView ? openTranscript(sessionId) : undefined), [inView, sessionId]);
  const [showClearedTurns, setShowClearedTurns] = useState(false);
  const [toolDensity, toggleToolDensity] = useToolDensityPref();
  return (
    <AcpFileRefContext.Provider value={{ onOpenFileRef, fileRefSession }}>
      <AgentProfileProvider profile={agentProfile}>
        <ToolDisplayModeProvider density={toolDensity}>
          <ToolExpansionProvider>
            <AcpRuntime
              sessionId={sessionId}
              acpWorkerState={acpWorkerState}
              sessionStopped={props.sessionStopped}
              sessionGeneration={props.sessionGeneration}
              sessionCursor={props.sessionCursor}
              sessionRuntimeEpoch={props.sessionRuntimeEpoch}
              sessionStopAttempt={props.sessionStopAttempt}
              archivedAt={archivedAt}
              snoozedUntil={snoozedUntil}
              queuedCount={queuedCount}
              showClearedTurns={showClearedTurns}
            >
              {(ctx) => (
                <BackgroundAgentsContext.Provider
                  value={{
                    sessionId,
                    agents: ctx.state.backgroundAgents,
                    subagents: ctx.state.subagents,
                    cancelSubagent: ctx.cancelSubagent,
                    workflowRuns: ctx.state.workflowRuns,
                    backgroundTasks: ctx.state.backgroundTasks,
                    openPane: props.onOpenAgentsPane,
                    readOnly: !!props.serverReadOnly || !!props.trashedAt || !!props.archivedAt,
                  }}
                >
                  <SandboxImageBuildingContext.Provider value={!!props.sandboxImageBuilding}>
                    <SessionTitleContext.Provider value={props.recreateContainer.title.trim() || "the Session"}>
                      <AcpChrome
                        view={props}
                        ctx={ctx}
                        showClearedTurns={showClearedTurns}
                        onToggleClearedTurns={() => setShowClearedTurns((v) => !v)}
                        toolDensity={toolDensity}
                        onToggleToolDensity={toggleToolDensity}
                      />
                    </SessionTitleContext.Provider>
                  </SandboxImageBuildingContext.Provider>
                </BackgroundAgentsContext.Provider>
              )}
            </AcpRuntime>
          </ToolExpansionProvider>
        </ToolDisplayModeProvider>
      </AgentProfileProvider>
    </AcpFileRefContext.Provider>
  );
}

/** Bottom padding reserving the soft keyboard where the layout viewport does
 *  not shrink for it (iOS regular Safari); 0 elsewhere. */
function structuredViewRootStyle(keyboardHeight: number): React.CSSProperties | undefined {
  return keyboardHeight > 0 ? { paddingBottom: keyboardHeight } : undefined;
}

/** Flex root publishing the keyboard reservation and both conversation font
 *  sizes (as rem); `index.css` picks the active size. */
export function StructuredViewRoot({ active = true, children }: { active?: boolean; children: React.ReactNode }) {
  const { keyboardHeight } = useMobileKeyboard();
  const { settings } = useWebSettings();
  const coarse = useIsCoarsePointer();
  return (
    <div
      data-testid="structured-view-root"
      className="group/pane acp-conversation-scope relative flex h-full flex-col bg-surface-900 text-text-primary"
      style={
        {
          ...structuredViewRootStyle(active ? keyboardHeight : 0),
          "--acp-conversation-font-size-mobile": conversationFontSizeRem(settings.structuredMobileFontSize),
          "--acp-conversation-font-size-desktop": conversationFontSizeRem(settings.structuredDesktopFontSize),
        } as React.CSSProperties
      }
    >
      <div
        aria-hidden="true"
        data-pane-frame
        className={`pointer-events-none absolute inset-0 z-20 ring-inset ${coarse ? "" : "ring-1 ring-surface-700/40"}`}
      />
      {children}
    </div>
  );
}

type Prefill = { id: string; text: string } | null;

interface ChromeProps {
  view: Props;
  ctx: AcpContext;
  showClearedTurns: boolean;
  onToggleClearedTurns: () => void;
  toolDensity: "detailed" | "compact";
  onToggleToolDensity: () => void;
}

function AcpChrome({
  view,
  ctx,
  showClearedTurns,
  onToggleClearedTurns,
  toolDensity,
  onToggleToolDensity,
}: ChromeProps) {
  const { sessionId, acpWorkerState, acpAgent } = view;
  const feedOnly = !!view.feedOnly;
  const { state, status } = ctx;
  const agentName = useAgentDisplayNames();
  const startingAgent =
    !feedOnly && isNewSessionStarting(state, ctx, acpWorkerState, !!view.startedBefore)
      ? agentName(state.agent ?? acpAgent)
      : null;
  const building = !!view.sandboxImageBuilding;
  const notRunning = feedOnly || building ? null : notRunningCopy(state, agentName(state.agent ?? acpAgent));
  // Neither can start until restored or unarchived, so nothing here may send (#4116).
  const readOnly = !!view.readOnly || !!view.trashedAt || !!view.archivedAt;
  const recovery = state.recovery ?? state.recoveryNotice;
  const nativeReady = status === "open" && nativeInputAvailable(state);
  const canDecide = (nonce: string) =>
    !readOnly && !view.serverReadOnly && status === "open" && canDecideRequest(state, nonce);
  // Rows before the latest `/clear` divider are the hidden history.
  const hiddenCount = lastClearIndex(state.activity);
  const [primerPrefill, setPrimerPrefill] = useState<Prefill>(null);
  // The usage-limit banner covers a cap park while the limit is still known.
  const exhaustedWithoutLimit = state.rateLimitRetriesExhausted === true && !state.rateLimit;
  // Phone-width only: fold the composer away for reading.
  const composerCollapsible = !useIsWideViewport();
  const serverDown = useServerDown();
  // Idle-dormant and rate-limit-parked Workers wake on a send, so they aren't down.
  const workerDown =
    !building &&
    (state.workerStopped || acpWorkerState === "absent") &&
    !state.workerRestarting &&
    !state.workerIdleStopped &&
    !state.rateLimitParked;
  const workerStarting = building || state.workerRestarting || acpWorkerState === "resuming";
  // Held here, not in the Stopped card: Start unmounts that card, and a refusal can come after. A new Agent session
  // clears it, and so does a startup error arriving or clearing, as its card or banner reports that failure.
  const start = useRespawnSession(sessionId, `${sessionId}:${state.startupRecoveries}:${state.startupError !== null}`);
  // Until the offline card says otherwise; it reports when its Reconnect leaves or enters the screen.
  const [offlineCardInView, setOfflineCardInView] = useState(true);
  // Only a stop is known to need a launch: an absent Worker may be one the Daemon has yet to reattach.
  const hostRefused = useSandboxRequired(workerDown && state.workerStopped && view.isSandboxed === false);
  const session = sessionState({
    building,
    agent: agentName(state.agent ?? acpAgent),
    incompatible: !nativeReady && state.incompatibleAgent ? `${adapterFix(state.incompatibleAgent)} to send.` : null,
    // A send would start the Session, which rebuilds the container without Recreate's warning.
    containerGone:
      !nativeReady && state.startupError && state.startupCause?.kind === "container_missing"
        ? composerBlockedReason(containerGoneRemedy(!!view.canRestartAgent, view.recreateContainer.block))
        : null,
    readOnly: !!view.serverReadOnly,
    conversationUnresolved:
      !nativeReady && (recovery !== null || (state.establishmentRevision !== null && !state.promptWakeEligible)),
    serverDown,
    // The app's Daemon-down banner speaks for every Session while it shows.
    offline: !serverDown && connectionRetriesExhausted(ctx),
    waitingFor: startingAgent,
    workerStarting,
    workerDown,
    hostRefused,
    stopped:
      pickWorkerStoppedVariant({
        workerStopped: state.workerStopped,
        startupError: state.startupError,
        trashedAt: view.trashedAt,
        archivedAt: view.archivedAt,
        snoozedUntil: view.snoozedUntil,
        workerStopping: acpWorkerState === "stopping",
      }) === "generic",
  });
  const [composerCollapsed, setComposerCollapsed] = useState(false);
  const {
    viewportRef,
    belowViewportRef,
    messagesContentRef,
    atBottom,
    isCoarse,
    keyboardOpen,
    scrollToBottom,
    scrollToMessage,
    requestEarlierHistory,
  } = useTranscriptScroll({
    sessionId,
    canLoadEarlierHistory: ctx.canLoadEarlierHistory,
    loadEarlierHistory: ctx.loadEarlierHistory,
    loadingEarlierHistory: ctx.loadingEarlierHistory,
    composerCollapsed,
    promptSeq: state.promptSeq,
    hasEverOpened: ctx.hasEverOpened,
    localInflight: state.inflightPromptIds.length > 0,
  });
  const focusAfterLeaving = useCallback(
    () => focusAfterCard(document.getElementById(`conversation-composer-${sessionId}`), viewportRef.current, isCoarse),
    [sessionId, viewportRef, isCoarse],
  );
  // Jump to latest goes away at the end, and Start once refused, each with its focus.
  const keepFocus = useCallback(
    (button: HTMLButtonElement) => () => {
      if (document.activeElement === button) focusAfterLeaving();
    },
    [focusAfterLeaving],
  );

  return (
    <StructuredViewRoot active={view.active}>
      <div>
        {view.selected !== false && (
          <AttentionChime
            muted={view.hidden}
            sessionId={sessionId}
            approvals={state.pendingApprovals.length + (view.accessRequest ? 1 : 0) + (view.pluginPrompts?.length ?? 0)}
            elicitations={state.pendingElicitations.length}
          />
        )}
        <PlanStrip plan={state.plan} />

        {(status !== "open" || state.lagged || exhaustedWithoutLimit || ctx.reconnecting) && (
          <SystemNotices
            status={status}
            lagged={state.lagged}
            rateLimitRetriesExhausted={exhaustedWithoutLimit}
            hasEverOpened={ctx.hasEverOpened}
            replayedWhileDown={ctx.replayedWhileDown}
            reconnecting={ctx.reconnecting}
            retryCount={ctx.retryCount}
            maxRetries={ctx.maxRetries}
            newSessionStarting={startingAgent !== null}
            reconnectHere={session.reconnectInStrip ? ctx.manualReconnect : null}
            offlineCardInView={session.card === "offline" && offlineCardInView}
          />
        )}

        <SessionBanners
          sessionId={sessionId}
          tool={view.tool}
          state={state}
          acpWorkerState={acpWorkerState}
          sessionStopped={view.sessionStopped}
          sessionRuntimeEpoch={view.sessionRuntimeEpoch}
          trashedAt={view.trashedAt}
          archivedAt={view.archivedAt}
          snoozedUntil={view.snoozedUntil}
          onRestore={view.onRestore}
          onSwitchToTerminal={view.onSwitchToTerminal}
          dismissError={ctx.dismissError}
          startingAgent={startingAgent}
          buildingImage={view.sandboxImageBuilding}
          canRestart={!!view.canRestartAgent}
          onRestarted={ctx.markRestartStarted}
          onRestartFailed={ctx.markRestartFailed}
          readOnly={readOnly || !!view.serverReadOnly || feedOnly}
          recoveryCurrent={status === "open" && !state.lagged && state.recoverySnapshotSeq !== null}
          onAttach={scrollToBottom}
          onRecoveryRestarted={ctx.manualReconnect}
          onRetryOperation={() => {
            if (!ctx.beginOperationRetry()) return;
            setComposerCollapsed(false);
          }}
        />
        {view.initialPromptError && (
          <div className={`${TRANSCRIPT_COLUMN} px-4 py-2`}>
            <PromptBlockedNote
              label="Initial prompt not sent"
              code={view.initialPromptErrorCode}
              message={view.initialPromptError}
            />
          </div>
        )}
      </div>

      <ThreadPrimitive.Root className="flex flex-1 flex-col min-h-0">
        <div className="relative flex min-h-0 flex-1 flex-col">
          <ThreadPrimitive.Viewport
            autoScroll={false}
            scrollToBottomOnInitialize={false}
            scrollToBottomOnRunStart={false}
            ref={viewportRef}
            data-testid="acp-viewport"
            {...(feedOnly ? { "data-focus-fallback": "transcript" } : {})}
            tabIndex={0}
            className={`flex-1 overflow-x-hidden overflow-y-auto [overflow-anchor:none] ${PROMPT_BAR_CLEARANCE}`}
          >
            {/* A phone's keyboard leaves too little of the conversation to cover any. */}
            {!keyboardOpen && (
              <PromptBar viewportRef={viewportRef} contentRef={messagesContentRef} onGo={scrollToMessage} />
            )}
            <div ref={messagesContentRef} data-phone-transcript className={`${TRANSCRIPT_COLUMN} px-4 py-6`}>
              {!readOnly && (
                <ThreadPrimitive.Empty>
                  {feedOnly ? (
                    <div data-testid="acp-empty-fed" className="mt-12 text-center text-sm text-text-muted">
                      Nothing from this agent's conversation yet.
                    </div>
                  ) : (
                    <EmptyState onPick={ctx.sendPrompt} notRunning={notRunning} />
                  )}
                </ThreadPrimitive.Empty>
              )}

              {state.activity.length > 0 && (
                <div className="mb-2 flex">
                  <ToolDensityToggle density={toolDensity} onToggle={onToggleToolDensity} />
                </div>
              )}

              {hiddenCount > 0 && (
                <ClearedTurnsBanner
                  hiddenCount={hiddenCount}
                  expanded={showClearedTurns}
                  onToggle={onToggleClearedTurns}
                />
              )}

              {ctx.canLoadEarlierHistory && (
                <div className="mb-3 flex justify-center">
                  <button
                    type="button"
                    onClick={requestEarlierHistory}
                    disabled={ctx.loadingEarlierHistory}
                    data-testid="acp-load-earlier"
                    className="h-8 rounded-md border border-surface-700 bg-surface-800 px-3 text-xs md:text-meta text-text-secondary hover:bg-surface-700 hover:text-text-primary transition-colors cursor-pointer disabled:cursor-default disabled:opacity-60"
                  >
                    {ctx.loadingEarlierHistory ? "Loading…" : "Load earlier messages"}
                  </button>
                </div>
              )}

              <DismissLabelledPromptContext.Provider value={ctx.dismissLabelledPrompt}>
                <PutBackLabelledPromptContext.Provider value={ctx.putBackLabelledPrompt}>
                  <ThreadPrimitive.Messages components={{ UserMessage, AssistantMessage }} />
                </PutBackLabelledPromptContext.Provider>
              </DismissLabelledPromptContext.Provider>
              <SendResultStatus
                rows={state.optimisticRows}
                serverRows={state.activity}
                error={state.interactionError}
              />

              <ThreadPrimitive.If running>
                {/* A turn parked on an approval, question or prompt card is waiting on the user, not
                    stalled; a stop in progress still shows, with its Force stop. */}
                {state.cancelling ||
                (state.pendingElicitations.length === 0 &&
                  state.pendingApprovals.length === 0 &&
                  !view.accessRequest &&
                  !view.pluginPrompts?.length) ? (
                  <div className="mt-3 ml-1">
                    <WorkingSpinner
                      thinking={state.thinking}
                      tool={state.inFlightTool?.name ?? null}
                      cancelling={state.cancelling}
                      cancelEscalatesAt={state.cancelEscalatesAt}
                      compacting={state.compacting}
                      lastActivityRef={ctx.lastActivityRef}
                      onForceEndTurn={ctx.forceEndTurn}
                    />
                  </div>
                ) : null}
              </ThreadPrimitive.If>

              {/* A pane's own fed surface draws its published approval; a worker's row
                  carries the same list for the cards the control stream answers. Kept
                  mounted with nothing pending so the last card can hand focus on. */}
              {feedOnly ? (
                <PaneApprovals
                  sessionId={view.sessionId}
                  approvals={view.paneApprovals ?? []}
                  readOnly={readOnly || !!view.serverReadOnly}
                  focusFallback={viewportRef}
                />
              ) : null}
              {view.accessRequest && (
                <AccessRequestCard
                  key={view.accessRequest.id}
                  sessionId={sessionId}
                  request={view.accessRequest}
                  peerTitle={view.accessPeerTitle}
                  peerLevel={view.accessPeerLevel}
                  onSessionMutation={view.onSessionMutation}
                />
              )}

              {view.pluginPrompts?.map((prompt) => (
                <PluginPromptCard
                  key={prompt.id}
                  sessionId={sessionId}
                  prompt={prompt}
                  sessionTitle={view.sessionTitle}
                  onSessionMutation={view.onSessionMutation}
                />
              ))}

              {state.pendingApprovals.map((approval) => (
                <ApprovalCard
                  key={approval.nonce}
                  approval={approval}
                  canDecide={canDecide(approval.nonce)}
                  onResolve={(decision, optionId) => {
                    if (!canDecide(approval.nonce))
                      return Promise.reject(
                        new Error("The agent is not ready for an answer. Try again when it is ready."),
                      );
                    return ctx.resolveApproval(approval.nonce, decision, optionId);
                  }}
                />
              ))}

              {state.pendingElicitations.map((elicitation) => {
                const allowed = canDecide(elicitation.nonce);
                const onResolve = (resolution: ElicitationResolution) => {
                  if (!allowed)
                    return Promise.reject(
                      new Error("The agent is not ready for an answer. Try again when it is ready."),
                    );
                  return ctx.resolveElicitation(elicitation.nonce, resolution);
                };
                switch (elicitation.mode) {
                  case "form":
                    return (
                      <AskUserQuestionCard
                        key={elicitation.nonce}
                        elicitation={elicitation}
                        canDecide={allowed}
                        onResolve={onResolve}
                      />
                    );
                  case "url":
                    return (
                      <fieldset key={elicitation.nonce} className="contents" disabled={!allowed}>
                        <UrlElicitationCard
                          elicitation={elicitation}
                          stale={!ctx.snapshotSeen || !allowed}
                          onResolve={onResolve}
                        />
                      </fieldset>
                    );
                }
              })}

              {start.state === "failed" && start.error && <StartFailedLine error={start.error} />}
              {session.card === "adapter" && !recovery && state.incompatibleAgent && (
                <AdapterCard
                  detail={state.incompatibleAgent}
                  sessionId={sessionId}
                  isSandboxed={view.isSandboxed}
                  recreateContainer={view.recreateContainer}
                  onSwitchToTerminal={view.onSwitchToTerminal}
                  // The composer stays mounted through recovery, so nothing else takes focus when the card goes.
                  onLeaveWithFocus={focusAfterLeaving}
                />
              )}
              {session.card === "container-gone" && !recovery && state.startupError && (
                <ContainerGoneCard
                  sessionId={sessionId}
                  message={state.startupError}
                  canRestart={!!view.canRestartAgent}
                  recreateContainer={view.recreateContainer}
                  newSession={view.newSessionLike}
                  onRestore={view.onRestore}
                  // As a Retry does, so the startup line replaces the card until the Agent starts or fails again.
                  onRecreated={() => ctx.markRestartStarted(state.restartEpoch, state.startupError ?? "")}
                />
              )}
              {session.card === "offline" && (
                <OfflineCard
                  hasEverOpened={ctx.hasEverOpened}
                  reconnect={ctx.manualReconnect}
                  onInView={setOfflineCardInView}
                />
              )}
              {session.card === "stopped" && !recovery && (
                <StoppedCard
                  start={start}
                  agent={agentName(state.agent ?? acpAgent)}
                  restartFailure={state.restartFailure}
                  canRestart={!!view.canRestartAgent}
                  canSend={!view.serverReadOnly && !serverDown && status === "open" && canSubmitPromptIntent(state)}
                  hostRefused={hostRefused}
                  startRef={keepFocus}
                />
              )}
            </div>
          </ThreadPrimitive.Viewport>
          {!atBottom && (
            <button
              ref={keepFocus}
              type="button"
              onClick={scrollToBottom}
              data-testid="acp-jump-to-bottom"
              aria-label="Jump to latest"
              title="Jump to latest"
              // Centered: the composer collapse handle owns the bottom-right corner.
              className="absolute bottom-3 left-1/2 z-10 inline-flex h-9 w-9 -translate-x-1/2 items-center justify-center rounded-full border border-surface-700 bg-surface-800/95 text-text-secondary shadow-lg backdrop-blur transition-colors hover:text-text-primary active:scale-95"
            >
              <ChevronDown className="h-5 w-5" />
            </button>
          )}
        </div>

        {/* Always mounted: the scroll observers need it even for a read-only session. */}
        <div ref={belowViewportRef}>
          {!readOnly && !feedOnly && (
            <ComposerDock
              view={view}
              ctx={ctx}
              canDecide={canDecide}
              primerPrefill={primerPrefill}
              setPrimerPrefill={setPrimerPrefill}
              collapsible={composerCollapsible}
              collapsed={composerCollapsed}
              onToggleCollapsed={() => setComposerCollapsed((v) => !v)}
              onExpand={() => setComposerCollapsed(false)}
              startingAgent={startingAgent}
              agent={agentName(state.agent ?? acpAgent)}
              session={session}
              workerDown={workerDown}
              workerStarting={workerStarting}
              onQueueEmptiedWithFocus={focusAfterLeaving}
            />
          )}
        </div>
      </ThreadPrimitive.Root>
    </StructuredViewRoot>
  );
}

/** Queue and failure strips plus the composer. Only the composer collapses:
 *  the strips carry actionable state. */
function ComposerDock({
  view,
  ctx,
  canDecide,
  primerPrefill,
  setPrimerPrefill,
  collapsible,
  collapsed,
  onToggleCollapsed,
  onExpand,
  startingAgent,
  agent,
  session,
  workerDown,
  workerStarting,
  onQueueEmptiedWithFocus,
}: {
  view: Props;
  ctx: AcpContext;
  canDecide: (nonce: string) => boolean;
  primerPrefill: Prefill;
  setPrimerPrefill: (prefill: Prefill) => void;
  collapsible: boolean;
  collapsed: boolean;
  onToggleCollapsed: () => void;
  onExpand: () => void;
  /** Set while a new Session starts, as for the startup line. */
  startingAgent: string | null;
  /** The Session's Agent by display name. */
  agent: string;
  session: SessionState;
  workerDown: boolean;
  workerStarting: boolean;
  onQueueEmptiedWithFocus: () => void;
}) {
  const { sessionId, acpWorkerState, acpAgent, acpProvider } = view;
  const { state, status } = ctx;
  const connecting =
    acpWorkerState === "running" && status !== "open" && !state.workerStopped && !state.workerRestarting;
  const agentName = useAgentDisplayNames();
  const signInAgent = state.agent ?? acpAgent ?? view.tool;
  const { clear_aliases: clearAliases, compact_aliases: compactAliases } = useAgentProfile();
  // The Daemon's solo commands: they run as their own turn, never steered into one.
  const soloAliases = useMemo(() => [...clearAliases, ...compactAliases], [clearAliases, compactAliases]);
  const { agentDefaultsHref, onOpenSettings } = view;
  const currentAgent = state.agent ?? acpAgent;
  // The Daemon resolves which profile and Agent the default saves under, as the spawn does.
  const modelDefault = useMemo(
    () =>
      agentDefaultsHref && onOpenSettings && currentAgent
        ? { sessionId, agent: currentAgent, open: () => onOpenSettings(agentDefaultsHref) }
        : null,
    [sessionId, agentDefaultsHref, onOpenSettings, currentAgent],
  );
  const scheduled = useScheduledPrompts(sessionId, view.active !== false);
  const serverDown = useServerDown();
  const { reason } = session;
  const blockedReason = reason?.blocking ? reason.text : null;
  const canSubmit = !blockedReason && status === "open" && canSubmitPromptIntent(state);
  // The composer's Send is off for an unconfirmed Clear, so the other ways to send are off too.
  const clearPaused = ctx.queueClearState !== null && ctx.queueClearState !== "pending";
  // Keep planning hands the reply to the composer, opening it first when a phone has it folded away. It expands
  // rather than toggles: a late reply runs this from an older render, after the user may have opened it already.
  const focusComposer = () => {
    if (collapsible) onExpand();
    requestAnimationFrame(() =>
      document.getElementById(`conversation-composer-${sessionId}`)?.querySelector("textarea")?.focus(),
    );
  };
  return (
    <>
      {/* A wide window has no line above the message box, so its distance to a notice comes from here. A dialog in
          here covers the page and takes no room. */}
      <div className="md:has-[>:not([role=dialog])]:pb-3">
        <UsageLimitSection
          sessionId={sessionId}
          sessionTitle={view.sessionTitle?.(sessionId)}
          currentTool={view.tool ?? ""}
          authStatus={state.authStatus}
          agent={state.agent ?? acpAgent}
          rateLimit={state.rateLimit}
          autoResume={view.rateLimitAutoResume}
          failoverTo={view.rateLimitFailoverTo}
          poolExhausted={view.rateLimitPoolExhausted}
          retriesExhausted={state.rateLimitRetriesExhausted === true}
          settingsHref={view.settingsHref ?? null}
          onPrefill={(text) => requestComposerPrefill(sessionId, text, "before")}
        />

        <QueuedPromptsStrip
          queued={state.queuedPrompts}
          onRemove={ctx.removeQueuedPrompt}
          onEdit={ctx.editQueuedPrompt}
          onClear={ctx.clearQueue}
          clearing={ctx.queueClearState !== null}
          unresolvedRemovals={state.unresolvedRemovals}
          onSendNow={ctx.sendQueuedNow}
          canSendNow={ctx.canSendQueuedNow}
          reason={queuedReason({
            agent,
            online: status === "open",
            anyPending: state.queuedPrompts.some((q) => q.pending && !q.waiting),
            waitingFor: startingAgent,
            rateLimitParked: state.rateLimitParked === true,
            rateLimit: state.rateLimit,
            rateLimitAutoResume: view.rateLimitAutoResume,
            workerDown,
            workerStarting,
            cancelling: state.cancelling,
            compacting: state.compacting,
            turnActive: state.turnActive,
            steerable: !ctx.sendNowInterruptsTurn,
            firstText: state.queuedPrompts[0]?.text,
            soloAliases,
          })}
          onStartAndSend={view.onStartSession}
          onStopTurn={ctx.stopTurn}
          blockedReason={blockedReason}
          soloAliases={soloAliases}
          agent={agent}
          onEmptiedWithFocus={onQueueEmptiedWithFocus}
        />

        <ScheduledPromptRows
          {...scheduled}
          turnActive={state.turnActive}
          readOnly={!!blockedReason}
          rateLimitParked={state.rateLimitParked === true}
          sendingPaused={clearPaused}
        />

        <RejectedPromptsStrip
          rejected={state.rejectedPrompts}
          onRetry={ctx.retryRejectedPrompt}
          onDismiss={ctx.dismissRejectedPrompt}
          disabled={!canSubmit || clearPaused || Boolean(state.integrationLost)}
        />

        <SessionNoticesStrip notices={visibleSessionNotices(state)} onDismiss={ctx.dismissSessionNotice} />

        <ModeSwitchFailedNotice failure={state.modeSwitchFailed} onDismiss={ctx.dismissModeSwitchFailed} />

        <ConfigOptionSwitchFailedNotice
          failure={state.configOptionSwitchFailed}
          configOptions={state.configOptions}
          onDismiss={ctx.dismissConfigOptionSwitchFailed}
        />

        <ContextPrimerBanner
          sessionId={sessionId}
          available={state.contextPrimerAvailable}
          onInsertPrimer={(text) =>
            setPrimerPrefill({ id: `primer-${state.contextPrimerAvailable?.resetSeq ?? 0}-${Date.now()}`, text })
          }
          onDismiss={ctx.dismissPrimer}
        />

        {canSubmit && !clearPaused && !ctx.operationRetryActive && (
          <CompactionReminderBanner
            state={state}
            onCompact={() => ctx.sendPrompt("/compact")}
            onDismiss={ctx.dismissCompactionReminder}
          />
        )}
      </div>

      {collapsible && (
        <NeedsYouBar
          ctx={ctx}
          canDecide={canDecide}
          onKeepPlanning={focusComposer}
          onEmptied={() =>
            document.querySelector<HTMLElement>(`[aria-controls="conversation-composer-${sessionId}"]`)?.focus()
          }
        />
      )}

      {collapsible && (
        <ChromeCollapseHandle
          collapsed={collapsed}
          onToggle={onToggleCollapsed}
          collapseLabel="Collapse message composer"
          expandLabel="Expand message composer"
          controlsId={`conversation-composer-${sessionId}`}
          testId="composer-collapse-toggle"
        />
      )}

      {ctx.operationRetryActive && (
        <div
          data-testid="operation-retry-composition"
          className="flex items-center justify-between gap-2 border-t border-surface-700 px-4 py-2 text-xs text-text-secondary"
        >
          <span>New input for this operation retry. Cancel discards this unsent draft.</span>
          <button
            type="button"
            data-testid="operation-retry-cancel"
            className="shrink-0 rounded border border-surface-600 px-2 py-1 text-text-primary hover:bg-surface-800"
            onClick={ctx.cancelOperationRetry}
          >
            Cancel retry
          </button>
        </div>
      )}

      <CollapsibleRegion id={`conversation-composer-${sessionId}`} collapsed={collapsible && collapsed}>
        <Composer
          active={view.active !== false}
          sessionId={sessionId}
          currentAgent={state.agent ?? acpAgent}
          currentProvider={acpProvider}
          waitingFor={startingAgent}
          blockedReason={blockedReason}
          sendReason={reason && !reason.blocking ? reason.text : null}
          serverDown={serverDown}
          connecting={connecting}
          availableModes={state.availableModes}
          currentModeId={state.currentModeId}
          legacyMode={state.mode}
          configOptions={state.configOptions}
          pendingConfigOption={state.pendingConfigOption}
          setConfigOption={ctx.setConfigOption}
          sessionUsage={state.sessionUsage}
          authStatus={state.authStatus}
          signIn={{
            sessionId,
            agentName: agentName(signInAgent),
            sandboxed: !!view.isSandboxed,
            onOpenTerminal: view.onOpenTerminal,
            canRestart: !!view.canRestartAgent && !state.recovery && !state.recoveryNotice,
            unansweredPromptId: unansweredPromptId(state),
          }}
          availableCommands={state.availableCommands}
          connected={status === "open" && nativeInputAvailable(state)}
          canCancelHostIntent={
            status === "open" &&
            state.nativeSnapshotSeq != null &&
            state.connectionUnavailable === null &&
            state.hostPromptIntent != null
          }
          canForceEndTurn={ctx.canForceEndTurn}
          stopTurn={ctx.stopTurn}
          canSubmit={canSubmit}
          turnActive={state.turnActive}
          enqueuePrompt={ctx.submitComposition}
          queueClearState={ctx.queueClearState}
          resumeAfterClear={ctx.resumeAfterClear}
          promptCapabilities={state.promptCapabilities}
          pendingAttachments={ctx.pendingAttachments}
          composerFieldRef={ctx.composerFieldRef}
          setPendingAttachments={ctx.setPendingAttachments}
          clearSentAttachments={ctx.clearSentAttachments}
          operationRetryActive={ctx.operationRetryActive}
          compositionControlRef={ctx.compositionControlRef}
          attachmentReadGenerationRef={ctx.attachmentReadGenerationRef}
          primerPrefill={primerPrefill}
          queuedPrompts={state.queuedPrompts}
          editQueuedPrompt={ctx.editQueuedPrompt}
          scheduled={scheduled}
          modelDefault={modelDefault}
          dictationOff={collapsible && collapsed}
          sessionTitle={view.sessionTitle?.(sessionId)}
        />
      </CollapsibleRegion>
    </>
  );
}

function EmptyState({ onPick, notRunning }: { onPick: (text: string) => Promise<unknown>; notRunning: string | null }) {
  if (notRunning)
    return (
      <div data-testid="acp-empty-not-running" className="mt-12 text-center text-sm text-text-muted">
        {notRunning}
      </div>
    );
  return (
    <div className="mt-12 flex flex-col items-center gap-4 text-center">
      <div className="text-sm text-text-muted">Ask the agent anything about this workspace.</div>
      <div className="flex flex-wrap justify-center gap-2">
        {STARTER_PROMPTS.map((p) => (
          <button
            key={p}
            type="button"
            onClick={() => void onPick(p)}
            className="rounded-full border border-surface-700 bg-surface-800/60 px-3 py-1 text-xs md:text-meta text-text-secondary hover:border-brand-600/60 hover:bg-surface-800 hover:text-text-primary"
          >
            {p}
          </button>
        ))}
      </div>
    </div>
  );
}

function ClearedTurnsBanner({
  hiddenCount,
  expanded,
  onToggle,
}: {
  hiddenCount: number;
  expanded: boolean;
  onToggle: () => void;
}) {
  return (
    <button
      type="button"
      onClick={onToggle}
      className="mb-4 w-full flex items-center gap-2 px-3 py-2 rounded-md border border-surface-700 bg-surface-800 text-text-secondary hover:bg-surface-700 hover:text-text-primary cursor-pointer text-sm"
      aria-expanded={expanded}
    >
      <ChevronDown
        size={14}
        className={`shrink-0 transition-transform ${expanded ? "" : "-rotate-90"}`}
        aria-hidden="true"
      />
      <span className="flex-1 text-left">
        {expanded ? "Hide" : "Show"} {hiddenCount} earlier turn
        {hiddenCount === 1 ? "" : "s"}
        <span className="text-meta text-text-secondary"> (cleared, not in the model's memory)</span>
      </span>
    </button>
  );
}
