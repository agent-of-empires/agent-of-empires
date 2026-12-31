// Phones collapse the composer footer's mode, model, effort, toggles and provider into a mode chip and an
// Options chip, each opening a bottom sheet sized for touch.

import { useEffect, useEffectEvent, useLayoutEffect, useMemo, useRef, useState, type ReactNode } from "react";
import { createPortal } from "react-dom";
import { ChevronDown, ChevronUp, ShieldCheck } from "lucide-react";

import { useFocusTrap } from "../../hooks/useFocusTrap";
import { useSwipeToClose } from "../../hooks/useSwipeToClose";
import type { AcpState, ConfigOptionDescriptor } from "../../lib/acpTypes";
import { useAgentProfile } from "../../lib/agentProfileContext";
import { resolveModeChannel, type ModeChannel } from "../../lib/modeChannel";
import { BACKDROP, MENU_OPTION_ROW, SHEET, SHEET_HANDLE } from "../../lib/surfaces";
import { UsageHint } from "./ComposerControls";
import { authStatusExplanation, modeTone, postLegacyMode } from "./composerControlUtils";
import { SignInButton, type SignInContext } from "./SignInPopover";
import { ModelDefaultItem, type ModelDefaultTarget } from "./SessionConfigControls";
import {
  buildMobileOptionRows,
  hasChangedMobileOption,
  isMobileOptionChanged,
  sessionOptionBaseline,
  type MobileChoiceRow,
  type MobileOptionRow,
  type MobileOptionsBaseline,
} from "./mobileComposerOptions";

interface Props {
  nativeAvailable: boolean;
  /** No agent runs, but a message starts one, with the model and effort picked until then. */
  asleep?: boolean;
  focusAfterModeWithdrawal: () => void;
  sessionId: string;
  availableModes: AcpState["availableModes"];
  currentModeId: AcpState["currentModeId"];
  legacyMode: AcpState["mode"];
  configOptions: AcpState["configOptions"];
  pendingConfigOption: AcpState["pendingConfigOption"];
  setConfigOption: (configId: string, value: string) => void | Promise<void>;
  provider: string | null;
  providerPending: string | null;
  onSetProvider?: (provider: string) => void | Promise<void>;
  providerLockedReason?: string | null;
  modelDefault?: ModelDefaultTarget | null;
  sessionUsage: AcpState["sessionUsage"];
  authStatus: AcpState["authStatus"];
  signIn?: SignInContext;
}

export function ComposerSheet({
  title,
  label,
  testId,
  onClose,
  children,
}: {
  title: string;
  label: string;
  testId: string;
  onClose: () => void;
  children: ReactNode;
}) {
  const ref = useRef<HTMLDivElement>(null);
  useFocusTrap(() => ref.current, { active: true, restoreFocus: true });
  const swipe = useSwipeToClose(ref, onClose);
  const closeEvent = useEffectEvent(onClose);
  useEffect(() => {
    // A pending pick disables the focused button, so focus can fall to the body while the sheet is open.
    const onKey = (e: KeyboardEvent) => {
      if (e.key !== "Escape") return;
      e.preventDefault();
      e.stopPropagation();
      closeEvent();
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, []);
  useLayoutEffect(() => {
    ref.current?.focus({ preventScroll: true });
  }, []);
  // On body, so the composer's sticky wrapper and its collapse tab neither stack over the sheet nor make it inert.
  return createPortal(
    <div className="fixed inset-0 z-40 flex flex-col justify-end">
      <div
        className={`absolute inset-0 ${BACKDROP}`}
        onClick={onClose}
        aria-hidden
        data-testid={`${testId}-backdrop`}
      />
      <div
        ref={ref}
        role="dialog"
        aria-modal="true"
        aria-label={label}
        tabIndex={-1}
        onKeyDown={(e) => {
          if (e.key !== "Escape") return;
          e.preventDefault();
          e.stopPropagation();
          onClose();
        }}
        className={`relative flex max-h-[85dvh] flex-col outline-none ${SHEET}`}
      >
        <div {...swipe} className="touch-none shrink-0">
          <div className={SHEET_HANDLE} aria-hidden />
          <div className="px-4 pt-2 pb-2 text-[15px] font-medium text-text-primary">{title}</div>
        </div>
        <div className="min-h-0 flex-1 overflow-y-auto px-3 pb-[max(12px,env(safe-area-inset-bottom))]">{children}</div>
      </div>
    </div>,
    document.body,
  );
}

function ModeSheet({
  sessionId,
  channel,
  onSelectConfig,
  onClose,
}: {
  sessionId: string;
  channel: ModeChannel;
  onSelectConfig: Props["setConfigOption"];
  onClose: () => void;
}) {
  const select = (id: string) => {
    if (id === channel.activeId || id === channel.pendingId) return;
    if (channel.kind === "config") void onSelectConfig(channel.configId, id);
    else void postLegacyMode(sessionId, id);
  };
  return (
    <ComposerSheet title="Mode" label="Mode" testId="mode-sheet" onClose={onClose}>
      <p className="px-1 pb-2 text-meta text-text-secondary">{channel.label}</p>
      <div role="group" aria-label="Mode" className="flex flex-col gap-1">
        {channel.modes.map((opt) => {
          const isActive = opt.id === channel.activeId;
          const isPending = opt.id === channel.pendingId;
          return (
            <button
              key={opt.id}
              type="button"
              aria-pressed={isActive}
              disabled={isPending}
              data-testid={`mobile-mode-option-${opt.id}`}
              onClick={() => select(opt.id)}
              className={[
                MENU_OPTION_ROW,
                "rounded-lg",
                isActive ? "bg-surface-700/40 text-text-primary" : "",
                isPending ? "opacity-50" : "",
              ].join(" ")}
            >
              <span
                className={`mt-0.5 inline-block size-2.5 shrink-0 rounded-full border ${modeTone(opt.id).dot}`}
                aria-hidden
              />
              <span className="min-w-0 flex-1">
                <span className="block font-medium text-text-primary">{opt.name}</span>
                {opt.description && <span className="block text-meta text-text-secondary">{opt.description}</span>}
              </span>
              {isActive && !isPending && <span className="shrink-0 text-[12px] text-brand-500">Active</span>}
              {isPending && <span className="shrink-0 text-[12px] text-text-dim">…</span>}
            </button>
          );
        })}
      </div>
    </ComposerSheet>
  );
}

function pendingForRow(
  row: MobileOptionRow,
  pendingConfigOption: Props["pendingConfigOption"],
  providerPending: string | null,
): string | null {
  if (row.kind === "choice" && row.configId === null) return providerPending;
  return pendingConfigOption?.configId === row.id ? pendingConfigOption.value : null;
}

function currentChoiceName(row: MobileChoiceRow): string {
  return row.options.find((opt) => opt.value === row.current)?.name ?? (row.current || "—");
}

function ChangedLine() {
  return <span className="block text-meta text-brand-400">Changed since you opened this</span>;
}

function RunOptionsSheet({
  nativeAvailable,
  asleep,
  rows,
  baseline,
  pendingConfigOption,
  providerPending,
  setConfigOption,
  onSetProvider,
  modelDefault,
  authStatus,
  signIn,
  sessionUsage,
  onClose,
}: {
  nativeAvailable: boolean;
  asleep?: boolean;
  rows: readonly MobileOptionRow[];
  baseline: MobileOptionsBaseline;
  pendingConfigOption: Props["pendingConfigOption"];
  providerPending: string | null;
  setConfigOption: Props["setConfigOption"];
  onSetProvider?: Props["onSetProvider"];
  modelDefault?: ModelDefaultTarget | null;
  authStatus: AcpState["authStatus"];
  signIn?: SignInContext;
  sessionUsage: AcpState["sessionUsage"];
  onClose: () => void;
}) {
  const [expanded, setExpanded] = useState<string | null>(null);
  const explanation = authStatus ? authStatusExplanation(authStatus) : null;
  return (
    <ComposerSheet title="Run options" label="Run options" testId="options-sheet" onClose={onClose}>
      <p className="px-1 pb-2 text-meta text-text-secondary">For this Session's next message.</p>
      <div className="flex flex-col gap-1">
        {rows.map((row) => {
          const pending = pendingForRow(row, pendingConfigOption, providerPending);
          const changed = isMobileOptionChanged(row, baseline);
          if (row.kind === "toggle") {
            const isOn = row.current === "on";
            return (
              <button
                key={row.id}
                type="button"
                role="switch"
                aria-checked={isOn}
                aria-label={row.name}
                disabled={!nativeAvailable || pending !== null}
                data-testid={`mobile-option-toggle-${row.id}`}
                onClick={() => void setConfigOption(row.id, isOn ? "off" : "on")}
                className={`${MENU_OPTION_ROW} rounded-lg ${pending !== null ? "opacity-50" : ""}`}
              >
                <span className="min-w-0 flex-1">
                  <span className="flex items-baseline gap-2">
                    <span className="font-medium text-text-primary">{row.name}</span>
                    <span className="ml-auto shrink-0 text-meta text-text-secondary">
                      {pending !== null ? "…" : isOn ? "On" : "Off"}
                    </span>
                  </span>
                  {row.description && <span className="block text-meta text-text-secondary">{row.description}</span>}
                  {changed && <ChangedLine />}
                </span>
              </button>
            );
          }
          const locked = !!row.lockedReason || (!nativeAvailable && !asleep && row.configId !== null);
          const isExpanded = expanded === row.id;
          const listId = `mobile-option-list-${row.id}`;
          return (
            <div key={row.id}>
              <button
                type="button"
                data-testid={`mobile-option-row-${row.id}`}
                aria-expanded={isExpanded}
                aria-controls={listId}
                disabled={locked}
                onClick={() => setExpanded(isExpanded ? null : row.id)}
                className={`${MENU_OPTION_ROW} rounded-lg ${row.lockedReason ? "opacity-60" : ""}`}
              >
                <span className="min-w-0 flex-1">
                  <span className="flex items-center gap-2">
                    <span className="font-medium text-text-primary">{row.name}</span>
                    <span className="ml-auto min-w-0 truncate text-right text-meta text-text-secondary">
                      {pending !== null ? "…" : currentChoiceName(row)}
                    </span>
                    <ChevronDown
                      className={`size-3.5 shrink-0 opacity-70 transition-transform ${isExpanded ? "rotate-180" : ""}`}
                      aria-hidden
                    />
                  </span>
                  {row.lockedReason && <span className="block text-meta text-text-secondary">{row.lockedReason}</span>}
                  {changed && <ChangedLine />}
                </span>
              </button>
              {isExpanded && (
                <div id={listId} className="mb-1 ml-3 border-l border-surface-700/50 pl-2">
                  <div role="group" aria-label={row.name} className="flex flex-col gap-0.5">
                    {row.options.map((opt) => {
                      const isCurrent = opt.value === row.current;
                      const isPending = pending === opt.value;
                      return (
                        <button
                          key={opt.value}
                          type="button"
                          aria-pressed={isCurrent}
                          disabled={isPending || locked}
                          data-testid={`mobile-option-${row.id}-value-${opt.value}`}
                          onClick={() => {
                            if (isCurrent || isPending || locked) return;
                            if (row.configId === null) void onSetProvider?.(opt.value);
                            else void setConfigOption(row.configId, opt.value);
                          }}
                          className={[
                            MENU_OPTION_ROW,
                            "rounded-md",
                            isCurrent ? "bg-surface-700/40 text-text-primary" : "",
                            isPending ? "opacity-50" : "",
                          ].join(" ")}
                        >
                          <span className="min-w-0 flex-1">
                            <span className="flex items-center gap-2">
                              <span className="block font-medium">{opt.name}</span>
                              {isPending && <span className="text-text-dim">…</span>}
                            </span>
                            {opt.description && (
                              <span className="block text-meta text-text-secondary">{opt.description}</span>
                            )}
                          </span>
                          {isCurrent && !isPending && (
                            <span className="shrink-0 text-[11px] text-brand-500">Active</span>
                          )}
                        </button>
                      );
                    })}
                  </div>
                  {row.isModel && modelDefault && (
                    <ModelDefaultItem
                      key={`${modelDefault.sessionId}\0${modelDefault.agent}`}
                      target={modelDefault}
                      option={
                        {
                          id: row.id,
                          name: row.name,
                          category: "model",
                          current_value: row.current,
                          options: row.options,
                        } satisfies ConfigOptionDescriptor
                      }
                      onDone={() => setExpanded(null)}
                      className="rounded-md border-t border-surface-700/50"
                    />
                  )}
                </div>
              )}
            </div>
          );
        })}
      </div>
      {(authStatus || sessionUsage) && (
        <div
          data-testid="mobile-options-plan-line"
          className="mt-2 flex flex-wrap items-center gap-x-2 gap-y-1 border-t border-surface-700/50 px-1 pt-2 text-meta text-text-secondary"
        >
          {authStatus &&
            (authStatus.kind === "none" ? (
              <SignInButton
                label={authStatus.label}
                explanation={explanation!}
                signIn={signIn}
                panelPlacement="fixed"
              />
            ) : (
              <span
                role="img"
                aria-label={explanation!}
                title={explanation!}
                className="inline-flex items-center gap-1.5"
              >
                <ShieldCheck className="size-3 shrink-0 opacity-70" aria-hidden />
                <span>Signed in with {authStatus.label}</span>
              </span>
            ))}
          {sessionUsage && (
            <span className="inline-flex items-center gap-1.5">
              {authStatus && <span aria-hidden>·</span>}
              <UsageHint usage={sessionUsage} />
            </span>
          )}
        </div>
      )}
      {modelDefault && (
        <div className="mt-2 border-t border-surface-700/50 px-1 pt-2">
          <button
            type="button"
            data-testid="mobile-options-defaults"
            onClick={() => {
              onClose();
              modelDefault.open();
            }}
            className="inline-flex min-h-11 w-full items-center text-left text-meta text-brand-400 hover:text-brand-300"
          >
            Defaults for new Sessions: Settings › New Sessions
          </button>
        </div>
      )}
    </ComposerSheet>
  );
}

export function MobileComposerControls({
  nativeAvailable,
  asleep,
  focusAfterModeWithdrawal,
  sessionId,
  availableModes,
  currentModeId,
  legacyMode,
  configOptions,
  pendingConfigOption,
  setConfigOption,
  provider,
  providerPending,
  onSetProvider,
  providerLockedReason,
  modelDefault,
  sessionUsage,
  authStatus,
  signIn,
}: Props) {
  const profile = useAgentProfile();
  const channel = resolveModeChannel({
    configOptions,
    availableModes,
    currentModeId,
    legacyMode,
    pendingConfigOption,
    allowLegacyFallback: profile.legacy_mode_fallback,
  });
  const rows = useMemo(
    () =>
      buildMobileOptionRows({
        configOptions,
        provider,
        includeProvider: !!onSetProvider,
        providerLockedReason: providerLockedReason ?? null,
      }),
    [configOptions, provider, onSetProvider, providerLockedReason],
  );
  const baseline = sessionOptionBaseline(sessionId, rows);
  const changed = hasChangedMobileOption(rows, baseline);
  const showOptions = rows.length > 0;
  const [sheet, setSheet] = useState<"mode" | "options" | null>(null);
  const open = (kind: "mode" | "options") => setSheet(kind);
  const close = () => setSheet(null);
  const optionsChip = useRef<HTMLButtonElement>(null);
  const modeAvailable = !!channel && nativeAvailable;
  if (sheet === "mode" && !modeAvailable) setSheet(null);
  const modeOpen = sheet === "mode" && modeAvailable;
  const wasModeOpen = useRef(false);
  const restoreAfterWithdrawal = useEffectEvent(focusAfterModeWithdrawal);
  useLayoutEffect(() => {
    const withdrawn = wasModeOpen.current && !modeAvailable;
    wasModeOpen.current = modeOpen;
    if (!withdrawn || document.activeElement !== document.body) return;
    if (optionsChip.current) optionsChip.current.focus({ preventScroll: true });
    else restoreAfterWithdrawal();
  }, [modeAvailable, modeOpen]);

  if (!channel && !showOptions) return null;
  const currentMode = channel ? (channel.modes.find((m) => m.id === channel.activeId) ?? channel.modes[0]!) : null;

  return (
    <>
      {channel && currentMode && (
        <button
          type="button"
          data-testid="composer-mode-chip"
          disabled={!nativeAvailable}
          aria-haspopup="dialog"
          aria-expanded={modeOpen}
          title={currentMode.description || `Mode: ${currentMode.name}`}
          aria-label={`Mode: ${currentMode.name}`}
          onClick={() => open("mode")}
          className={[
            "inline-flex min-h-11 min-w-11 max-w-[7rem] shrink items-center gap-1 rounded-md border px-1.5 py-1 text-[11px] font-medium",
            "transition-colors",
            modeTone(channel.activeId).chip,
          ].join(" ")}
        >
          <span className="truncate">{currentMode.name}</span>
          <ChevronUp className="size-3 shrink-0 opacity-70" aria-hidden />
        </button>
      )}
      {showOptions && (
        <button
          type="button"
          data-testid="composer-options-chip"
          ref={optionsChip}
          aria-haspopup="dialog"
          aria-expanded={sheet === "options"}
          aria-label={changed ? "Options, changed since you opened this" : "Options"}
          onClick={() => open("options")}
          className="inline-flex min-h-11 shrink-0 items-center gap-1 rounded-md border border-surface-700 bg-surface-800/60 px-1.5 py-1 text-[11px] font-medium text-text-secondary transition-colors hover:border-brand-600/60 hover:text-text-primary"
        >
          <span>Options</span>
          {changed && (
            <span
              data-testid="composer-options-dot"
              className="size-1.5 shrink-0 rounded-full bg-brand-500"
              aria-hidden
            />
          )}
        </button>
      )}
      {modeOpen && channel && (
        <ModeSheet sessionId={sessionId} channel={channel} onSelectConfig={setConfigOption} onClose={close} />
      )}
      {sheet === "options" && showOptions && (
        <RunOptionsSheet
          nativeAvailable={nativeAvailable}
          asleep={asleep}
          rows={rows}
          baseline={baseline}
          pendingConfigOption={pendingConfigOption}
          providerPending={providerPending}
          setConfigOption={setConfigOption}
          onSetProvider={onSetProvider}
          modelDefault={modelDefault}
          authStatus={authStatus}
          signIn={signIn}
          sessionUsage={sessionUsage}
          onClose={close}
        />
      )}
    </>
  );
}
