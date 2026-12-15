import { useState } from "react";
import type { InstallAdapterFailure } from "../../lib/api";
import type { StructuredBlock } from "../../lib/acpCapableTools";
import { CommandBlock } from "../acp/RecoveryActionRow";
import { splitInstallHint } from "../acp/adapterRecovery";

const FIX = "min-h-11 md:min-h-7 text-brand-500 hover:underline cursor-pointer";

/** The sentence under the View row, and its fix where this dashboard can act on it. */
export function StructuredViewReason({
  block,
  name,
  installCommand,
  installable = false,
  canFix,
  onOpenSettings,
  installing = false,
  installError = null,
  onInstall,
}: {
  block: StructuredBlock;
  /** The Agent as copy names it. */
  name: string;
  installCommand?: string;
  /** aoe pins this adapter and can install it, so Install it is offered. */
  installable?: boolean;
  /** False on read-only and CityHall dashboards. */
  canFix: boolean;
  onOpenSettings: () => void;
  /** The caller owns the install, so its progress outlives this component. */
  installing?: boolean;
  /** The last install's failure, null while none has failed. */
  installError?: InstallAdapterFailure | null;
  /** Starts the adapter install. */
  onInstall?: () => void;
}) {
  const [showInstall, setShowInstall] = useState(false);
  const fix = (() => {
    if (!canFix) return null;
    if (block === "not_allowed")
      return (
        <button type="button" className={FIX} onClick={onOpenSettings}>
          Change in Settings
        </button>
      );
    // `agent_acp_cmd` is local_only, so the dashboard's Settings can't show it.
    if (block === "no_command")
      return <span>Set one in the terminal app's Settings, under Agents › Use in Structured view.</span>;
    if (block === "adapter_missing" && installable && onInstall && (!installError || installError.retry))
      return (
        <button
          type="button"
          className={FIX}
          title={installCommand}
          // aria-disabled, not disabled: a disabled button drops keyboard focus mid-install.
          aria-disabled={installing}
          onClick={() => !installing && onInstall()}
        >
          {installing ? "Installing…" : "Install it"}
        </button>
      );
    if (block === "adapter_missing" && installCommand)
      return (
        <button type="button" className={FIX} aria-expanded={showInstall} onClick={() => setShowInstall((v) => !v)}>
          {showInstall ? "Hide install command" : "Show install command"}
        </button>
      );
    return null;
  })();
  const sentence = {
    not_allowed: `Structured view isn't allowed for ${name} on this machine.`,
    no_command: `${name} has no Structured view command.`,
    no_adapter: `${name} has no ACP adapter, so it runs in Terminal view.`,
    adapter_missing: `${name}'s ACP adapter isn't installed where the Daemon runs.`,
  }[block];
  return (
    <div data-testid="wizard-structured-reason">
      <span className="inline-flex flex-wrap items-center gap-x-2">
        <span>{sentence}</span>
        {fix}
      </span>
      {/* Persistent, so the change to Installing is announced; the button's name alone may not be. */}
      {onInstall && (
        <span role="status" className="sr-only">
          {installing ? `Installing ${name}'s ACP adapter…` : ""}
        </span>
      )}
      {installError && (
        <p role="alert" className="text-status-error">
          {installError.message}
        </p>
      )}
      {canFix && block === "adapter_missing" && showInstall && installCommand && (
        <CommandBlock {...splitInstallHint(installCommand)} testId="wizard-structured-install-command" />
      )}
    </div>
  );
}
