import { useState } from "react";
import type { StructuredBlock } from "../../lib/acpCapableTools";
import { CommandBlock } from "../acp/RecoveryActionRow";
import { splitInstallHint } from "../acp/adapterRecovery";

const FIX = "min-h-11 md:min-h-7 text-brand-500 hover:underline cursor-pointer";

/** The sentence under the View row, and its fix where this dashboard can act on it. */
export function StructuredViewReason({
  block,
  name,
  agentMissing,
  installCommand,
  canFix,
  onOpenSettings,
}: {
  block: StructuredBlock;
  /** The Agent as copy names it. */
  name: string;
  /** The Agent itself isn't installed, which the note under its row explains. */
  agentMissing: boolean;
  installCommand?: string;
  /** False on read-only and CityHall dashboards. */
  canFix: boolean;
  onOpenSettings: () => void;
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
    no_adapter: `${name} has no connector, so it runs in Terminal view.`,
    // No command means aoe installs the adapter itself, so what's missing is the agent's CLI or setup.
    adapter_missing: installCommand
      ? `${name}'s connector isn't installed where the Daemon runs.`
      : agentMissing
        ? `${name} isn't installed where aoe runs.`
        : `${name} isn't ready for Structured view where the Daemon runs. Run aoe acp doctor there to see why.`,
  }[block];
  return (
    <div data-testid="wizard-structured-reason">
      <span className="inline-flex flex-wrap items-center gap-x-2">
        <span>{sentence}</span>
        {fix}
      </span>
      {canFix && block === "adapter_missing" && showInstall && installCommand && (
        <CommandBlock {...splitInstallHint(installCommand)} testId="wizard-structured-install-command" />
      )}
    </div>
  );
}
