// Structured view conversation surface. assistant-ui renders the thread shell;
// state lives in AcpRuntime and is only fed to assistant-ui, never owned by it.

import { useMemo, useState } from "react";
import { ThreadPrimitive } from "@assistant-ui/react";
import { ChevronDown } from "lucide-react";

import { useIsCoarsePointer } from "../../hooks/useIsCoarsePointer";
import { useIsWideViewport } from "../../hooks/useIsWideViewport";
import { useMobileKeyboard } from "../../hooks/useMobileKeyboard";
import { useWebSettings } from "../../hooks/useWebSettings";
import { lastClearIndex } from "../../lib/acpHistoryWindow";
import {
  canDecideRequest,
  canSubmitPromptIntent,
  nativeInputAvailable,
  visibleSessionNotices,
} from "../../lib/acpTypes";
import { useAgentDisplayNames } from "../../lib/agentDisplayName";
import { isNewSessionStarting, notRunningCopy } from "./startupWait";
import { AgentProfileProvider, useAgentProfile } from "../../lib/agentProfileContext";
import type { AgentProfile } from "../../lib/agentProfile";
import { queuedReason } from "./queuedReason";
import { conversationFontSizeRem } from "../../lib/conversationFontSize";
import type { FileRef, FileRefSession } from "../../lib/fileRef";
import { ChromeCollapseHandle, CollapsibleRegion } from "../CollapsibleChrome";
import { AcpFileRefContext } from "./AcpFileRefContext";
import { AcpRuntime, type AcpContext } from "./AcpRuntime";
import { ApprovalCard } from "./ApprovalCard";
import { AskUserQuestionCard } from "./AskUserQuestionCard";
import { AttentionChime } from "./AttentionChime";
import { BackgroundAgentsContext } from "./backgroundAgentsContext";
import { CompactionReminderBanner } from "./CompactionReminderBanner";
import { Composer } from "./Composer";
import { AuthStatusHint } from "./ComposerControls";
import { ContextPrimerBanner } from "./ContextPrimerBanner";
import { PlanStrip } from "./PlanStrip";
import { ModeSwitchFailedNotice, QueuedPromptsStrip, RejectedPromptsStrip, SessionNoticesStrip } from "./PromptStrips";
import type { NewSessionLike } from "./ContainerGoneBanner";
import { SessionBanners } from "./SessionBanners";
import { composerBlockedReason, containerGoneRemedy } from "./containerGone";
import type { RecreateContainer } from "../sidebar/sessionActionTargets";
import { ConfigOptionSwitchFailedNotice } from "./SessionConfigControls";
import { StartupErrorScreen } from "./StartupErrorScreen";
import { SystemNotices } from "./SystemNotices";
import { TRANSCRIPT_COLUMN } from "./transcriptColumn";
import { AssistantMessage, UserMessage } from "./ThreadMessages";
import { UsageLimitSection } from "./UsageLimitBanner";
import { ToolExpansionProvider } from "./ToolExpansion";
import { ToolDensityToggle, ToolDisplayModeProvider, useToolDensityPref } from "./ToolDisplayMode";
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
  onOpenAgentsPane?: (agentId?: string) => void;
  /** The server is read-only, so the session cannot be interrupted. */
  serverReadOnly?: boolean;
  /** Opens the switch-view confirmation; omitted on a read-only server. */
  onSwitchToTerminal?: () => void;
  /** Shows this Session's paired shell; omitted where the terminal can't be used. */
  onOpenTerminal?: (mode: ShellMode) => void;
  /** Whether the server lets the dashboard restart the Agent. */
  canRestartAgent?: boolean;
  /** Opens the wizard for a Session like this one; omitted on a read-only server. */
  newSessionLike?: NewSessionLike;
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
                  <AcpChrome
                    view={props}
                    ctx={ctx}
                    showClearedTurns={showClearedTurns}
                    onToggleClearedTurns={() => setShowClearedTurns((v) => !v)}
                    toolDensity={toolDensity}
                    onToggleToolDensity={toggleToolDensity}
                  />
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
      className="group/pane acp-conversation-scope relative flex h-full flex-col bg-surface-900 text-text-primary max-md:[&:has(>[data-phone-banners]:empty)_[data-phone-transcript]]:pt-[calc(var(--phone-overlay-top,0px)+1.5rem)]"
      style={
        {
          ...structuredViewRootStyle(active ? keyboardHeight : 0),
          "--acp-conversation-font-size-mobile": conversationFontSizeRem(settings.structuredMobileFontSize),
          "--acp-conversation-font-size-desktop": conversationFontSizeRem(settings.structuredDesktopFontSize),
        } as React.CSSProperties
      }
    >
      {/* Same frame as the terminal pane: bright while focus is inside, faint otherwise. */}
      <div
        aria-hidden="true"
        data-pane-frame
        className={`pointer-events-none absolute inset-0 z-10 ring-inset transition-shadow ${
          coarse ? "" : "ring-1 ring-surface-700/40 group-focus-within/pane:ring-terminal-active"
        }`}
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
  const { state, status } = ctx;
  const agentName = useAgentDisplayNames();
  const startingAgent = isNewSessionStarting(state, ctx, acpWorkerState, !!view.startedBefore)
    ? agentName(state.agent ?? acpAgent)
    : null;
  const notRunning = notRunningCopy(state, agentName(state.agent ?? acpAgent));
  // Neither can start until restored or unarchived, so nothing here may send (#4116).
  const readOnly = !!view.readOnly || !!view.trashedAt || !!view.archivedAt;
  const nativeReady = status === "open" && nativeInputAvailable(state);
  const canDecide = (nonce: string) => !readOnly && status === "open" && canDecideRequest(state, nonce);
  // Rows before the latest `/clear` divider are the hidden history.
  const hiddenCount = lastClearIndex(state.activity);
  const [primerPrefill, setPrimerPrefill] = useState<Prefill>(null);
  // The usage-limit banner covers a cap park while the limit is still known.
  const exhaustedWithoutLimit = state.rateLimitRetriesExhausted === true && !state.rateLimit;
  // Phone-width only: fold the composer away for reading.
  const composerCollapsible = !useIsWideViewport();
  const [composerCollapsed, setComposerCollapsed] = useState(false);
  const {
    viewportRef,
    belowViewportRef,
    messagesContentRef,
    atBottom,
    isCoarse,
    scrollToBottom,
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

  // Structured compatibility diagnostics do not override a current healthy native receipt.
  if (state.incompatibleAgent && !nativeReady && !state.recovery && !state.recoveryNotice) {
    return (
      <div className="flex h-full flex-col bg-surface-900 text-text-primary">
        <StartupErrorScreen
          detail={state.incompatibleAgent}
          sessionId={sessionId}
          isSandboxed={view.isSandboxed}
          recreateContainer={view.recreateContainer}
          onSwitchToTerminal={view.onSwitchToTerminal}
        />
      </div>
    );
  }
  return (
    <StructuredViewRoot active={view.active}>
      {/* A phone's header floats over the transcript; banners stay clear of it, and the transcript scrolls under. */}
      <div data-phone-banners className="max-md:mt-[var(--phone-overlay-top,0px)] max-md:empty:mt-0">
        {view.selected !== false && (
          <AttentionChime
            sessionId={sessionId}
            approvals={state.pendingApprovals.length}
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
            manualReconnect={ctx.manualReconnect}
            newSessionStarting={startingAgent !== null}
          />
        )}

        <SessionBanners
          sessionId={sessionId}
          tool={view.tool}
          state={state}
          acpWorkerState={acpWorkerState}
          trashedAt={view.trashedAt}
          archivedAt={view.archivedAt}
          snoozedUntil={view.snoozedUntil}
          onRestore={view.onRestore}
          onSwitchToTerminal={view.onSwitchToTerminal}
          dismissError={ctx.dismissError}
          startingAgent={startingAgent}
          canRestart={!!view.canRestartAgent}
          onStartupRestarted={ctx.markRestartStarted}
          onRestartFailed={ctx.markRestartFailed}
          readOnly={readOnly}
          recoveryCurrent={status === "open" && !state.lagged && state.nativeSnapshotSeq !== null}
          onAttach={scrollToBottom}
          onRestarted={ctx.manualReconnect}
          onRetryOperation={() => {
            if (!ctx.beginOperationRetry()) return;
            setComposerCollapsed(false);
          }}
          recreateContainer={view.recreateContainer}
          newSession={view.newSessionLike}
        />
      </div>

      <ThreadPrimitive.Root className="flex flex-1 flex-col min-h-0">
        <div className="relative flex min-h-0 flex-1 flex-col">
          <ThreadPrimitive.Viewport
            autoScroll={false}
            ref={viewportRef}
            data-testid="acp-viewport"
            tabIndex={0}
            className="flex-1 overflow-x-hidden overflow-y-auto [overflow-anchor:none]"
          >
            <div ref={messagesContentRef} data-phone-transcript className={`${TRANSCRIPT_COLUMN} px-4 py-6`}>
              {!readOnly && (
                <ThreadPrimitive.Empty>
                  <EmptyState onPick={ctx.sendPrompt} notRunning={notRunning} />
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
                    className="h-8 rounded-md border border-surface-700 bg-surface-800 px-3 text-xs text-text-secondary hover:bg-surface-700 hover:text-text-primary transition-colors cursor-pointer disabled:cursor-default disabled:opacity-60"
                  >
                    {ctx.loadingEarlierHistory ? "Loading…" : "Load earlier messages"}
                  </button>
                </div>
              )}

              <ThreadPrimitive.Messages components={{ UserMessage, AssistantMessage }} />

              <ThreadPrimitive.If running>
                {/* A turn parked on an approval or question is waiting on the user, not stalled. */}
                {state.pendingElicitations.length === 0 && state.pendingApprovals.length === 0 ? (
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

              {state.pendingApprovals.map((approval) => (
                <ApprovalCard
                  key={approval.nonce}
                  approval={approval}
                  canDecide={canDecide(approval.nonce)}
                  onResolve={(decision, optionId) => {
                    if (!canDecide(approval.nonce)) return Promise.reject(new Error("Decision authority unavailable"));
                    return ctx.resolveApproval(approval.nonce, decision, optionId);
                  }}
                />
              ))}

              {state.pendingElicitations.map((elicitation) => (
                <fieldset key={elicitation.nonce} disabled={!canDecide(elicitation.nonce)} className="contents">
                  <AskUserQuestionCard
                    elicitation={elicitation}
                    canDecide={canDecide(elicitation.nonce)}
                    onResolve={(resolution) => {
                      if (!canDecide(elicitation.nonce))
                        return Promise.reject(new Error("Decision authority unavailable"));
                      return ctx.resolveElicitation(elicitation.nonce, resolution);
                    }}
                  />
                </fieldset>
              ))}
            </div>
          </ThreadPrimitive.Viewport>
          {isCoarse && !atBottom && (
            <button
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
          {view.readOnly && !view.trashedAt && !view.archivedAt && state.authStatus && (
            <div className="flex items-center border-t border-surface-700 px-4 py-2 text-xs">
              <AuthStatusHint
                authStatus={state.authStatus}
                signIn={{
                  sessionId,
                  agent: state.agent ?? acpAgent ?? view.tool,
                  agentName: agentName(state.agent ?? acpAgent ?? view.tool),
                  sandboxed: !!view.isSandboxed,
                  canRestart: false,
                }}
              />
            </div>
          )}
          {!readOnly && (
            <ComposerDock
              view={view}
              ctx={ctx}
              primerPrefill={primerPrefill}
              setPrimerPrefill={setPrimerPrefill}
              collapsible={composerCollapsible}
              collapsed={composerCollapsed}
              onToggleCollapsed={() => setComposerCollapsed((v) => !v)}
              startingAgent={startingAgent}
              agent={agentName(state.agent ?? acpAgent)}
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
  primerPrefill,
  setPrimerPrefill,
  collapsible,
  collapsed,
  onToggleCollapsed,
  startingAgent,
  agent,
}: {
  view: Props;
  ctx: AcpContext;
  primerPrefill: Prefill;
  setPrimerPrefill: (prefill: Prefill) => void;
  collapsible: boolean;
  collapsed: boolean;
  onToggleCollapsed: () => void;
  /** Set while a new Session starts, as for the startup line. */
  startingAgent: string | null;
  /** The Session's Agent by display name. */
  agent: string;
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
  // A send would start the Session, which rebuilds the container without Recreate's warning.
  const blockedReason =
    state.startupError && state.startupCause?.kind === "container_missing"
      ? composerBlockedReason(containerGoneRemedy(!!view.canRestartAgent, view.recreateContainer.block))
      : null;
  return (
    <>
      <UsageLimitSection
        sessionId={sessionId}
        currentTool={view.tool ?? ""}
        authStatus={state.authStatus}
        agent={state.agent ?? acpAgent}
        rateLimit={state.rateLimit}
        autoResume={view.rateLimitAutoResume}
        failoverTo={view.rateLimitFailoverTo}
        retriesExhausted={state.rateLimitRetriesExhausted === true}
        settingsHref={view.settingsHref ?? null}
        onPrefill={(text) => setPrimerPrefill({ id: `rate-limit-recovery-${Date.now()}`, text })}
      />

      <QueuedPromptsStrip
        queued={state.queuedPrompts}
        onRemove={ctx.removeQueuedPrompt}
        onEdit={ctx.editQueuedPrompt}
        onClear={ctx.clearQueue}
        onSendNow={ctx.sendQueuedNow}
        canSendNow={ctx.canSendQueuedNow}
        reason={queuedReason({
          agent,
          online: status === "open",
          anyPending: state.queuedPrompts.some((q) => q.pending),
          waitingFor: startingAgent,
          rateLimitParked: state.rateLimitParked === true,
          rateLimit: state.rateLimit,
          rateLimitAutoResume: view.rateLimitAutoResume,
          // Idle-dormant and rate-limit-parked Workers wake on a send, so they aren't down.
          workerDown:
            (state.workerStopped || acpWorkerState === "absent") && !state.workerRestarting && !state.workerIdleStopped,
          workerStarting: state.workerRestarting || acpWorkerState === "resuming",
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
      />

      <RejectedPromptsStrip
        rejected={state.rejectedPrompts}
        onRetry={ctx.retryRejectedPrompt}
        onDismiss={ctx.dismissRejectedPrompt}
        disabled={
          !!blockedReason || status !== "open" || !canSubmitPromptIntent(state) || Boolean(state.integrationLost)
        }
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

      {!blockedReason && (
        <CompactionReminderBanner
          state={state}
          onCompact={async () => {
            await ctx.sendPrompt("/compact");
          }}
          onDismiss={ctx.dismissCompactionReminder}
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
            agent: signInAgent,
            agentName: agentName(signInAgent),
            sandboxed: !!view.isSandboxed,
            onOpenTerminal: view.onOpenTerminal,
            canRestart: !!view.canRestartAgent,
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
          canSubmit={status === "open" && canSubmitPromptIntent(state)}
          turnActive={state.turnActive}
          enqueuePrompt={ctx.sendPrompt}
          promptCapabilities={state.promptCapabilities}
          pendingAttachments={ctx.pendingAttachments}
          setPendingAttachments={ctx.setPendingAttachments}
          operationRetryActive={ctx.operationRetryActive}
          compositionControlRef={ctx.compositionControlRef}
          attachmentReadGenerationRef={ctx.attachmentReadGenerationRef}
          primerPrefill={primerPrefill}
          queuedPrompts={state.queuedPrompts}
          editQueuedPrompt={ctx.editQueuedPrompt}
          modelDefault={modelDefault}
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
            className="rounded-full border border-surface-700 bg-surface-800/60 px-3 py-1 text-xs text-text-secondary hover:border-brand-600/60 hover:bg-surface-800 hover:text-text-primary"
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
        <span className="text-text-dim"> (cleared, not in the model's memory)</span>
      </span>
    </button>
  );
}
