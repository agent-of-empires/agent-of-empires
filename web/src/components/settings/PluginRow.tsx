import { useState } from "react";
import { ChevronRight } from "lucide-react";

import type { PluginUpdateStatus, PluginView } from "../../lib/api";
import { BUTTON_SECONDARY_SM } from "../../lib/surfaces";
import { OverflowMenu, type OverflowItem } from "../OverflowMenu";
import { CopyCommand } from "../UpdateBanner";
import { WARNING_PILL } from "./PluginBadges";
import { PluginIdentityIcon } from "./PluginIdentityIcon";
import { githubUrl, hostUpgradeHint, withdrawnHint } from "./installedPlugins";
import { SuggestionSwitch } from "./suggestionsShared";

export const WEB_PLUGIN_ID = "aoe.web";

interface Props {
  plugin: PluginView;
  update: PluginUpdateStatus | undefined;
  readOnly: boolean;
  toggleBusy: boolean;
  updating: boolean;
  onOpen: () => void;
  onToggle: (enabled: boolean) => void;
  onUpdate: () => void;
  /** `opener` is the row's ⋯, for the confirm to hand focus back to. */
  onUninstall: (opener: HTMLElement | null) => void;
}

/** One installed plugin in the list. The row opens the plugin's page; its switch, Update and ⋯ work from here too. */
export function PluginRow({
  plugin,
  update,
  readOnly,
  toggleBusy,
  updating,
  onOpen,
  onToggle,
  onUpdate,
  onUninstall,
}: Props) {
  const repo = githubUrl(plugin.source);
  const hint = plugin.withdrawn ? withdrawnHint(update, readOnly) : hostUpgradeHint(update);
  const [row, setRow] = useState<HTMLDivElement | null>(null);
  const uninstall = () => onUninstall(row?.querySelector<HTMLElement>('[aria-haspopup="menu"]') ?? null);
  const menu: OverflowItem[] = [
    ...(plugin.source ? [{ label: "Uninstall", onClick: uninstall }] : []),
    ...(repo ? [{ label: "View on GitHub", onClick: () => void window.open(repo, "_blank", "noopener") }] : []),
  ];
  const updateButton = !readOnly && update?.needs_update && (
    <button
      type="button"
      // On a phone it takes its own line under the text, lined up with it.
      className={`${BUTTON_SECONDARY_SM} relative max-md:order-last max-md:ml-8`}
      disabled={updating}
      onClick={onUpdate}
      data-testid={`plugin-update-${plugin.id}`}
    >
      {updating ? "Checking…" : update.available ? `Update to ${update.available}` : "Update"}
    </button>
  );
  return (
    // The name's button covers the row, so all of it opens the page while each control keeps its own clicks.
    <div
      ref={setRow}
      className="relative flex items-center gap-3 px-4 py-3 transition-colors max-md:flex-wrap first:rounded-t-[inherit] last:rounded-b-[inherit] hover:bg-surface-700/30"
      data-testid={`plugin-${plugin.id}`}
    >
      <PluginIdentityIcon
        icon={plugin.icon}
        iconAssetUrl={plugin.icon_asset_url}
        className="size-5 text-text-secondary"
        testId={`plugin-icon-${plugin.id}`}
      />
      <div className="min-w-0 flex-1">
        <div className="flex flex-wrap items-baseline gap-x-2 gap-y-1">
          <button
            type="button"
            className="cursor-pointer text-[15px] md:text-sm font-medium text-text-primary after:absolute after:inset-0"
            onClick={onOpen}
            data-testid={`plugin-open-${plugin.id}`}
          >
            {plugin.name}
          </button>
          {!plugin.builtin && (
            <span className="font-mono text-[12px] md:text-meta text-text-dim">{plugin.version}</span>
          )}
          {plugin.needs_reapproval && (
            <span className={WARNING_PILL} data-testid={`plugin-needs-approval-${plugin.id}`}>
              needs approval
            </span>
          )}
          {plugin.withdrawn && <span className={WARNING_PILL}>withdrawn</span>}
          {plugin.validation === "dev" && <span className={WARNING_PILL}>dev</span>}
        </div>
        {plugin.id === WEB_PLUGIN_ID ? (
          // The command sits above the row's open button, so selecting or copying it doesn't open the page.
          <p className="relative mt-0.5 text-meta text-text-secondary">
            This dashboard. Turn it off to use AoE only in the terminal; to get it back, run{" "}
            <CopyCommand command={`aoe plugin enable ${WEB_PLUGIN_ID}`} />
          </p>
        ) : (
          <p className="mt-0.5 truncate text-meta text-text-secondary">{plugin.description}</p>
        )}
        {hint && (
          <p className="mt-0.5 text-meta text-text-secondary">
            {plugin.withdrawn && "This version was withdrawn. "}
            {hint}
          </p>
        )}
        {update?.error && (
          <p className="mt-0.5 text-meta text-status-error-text">Update check failed: {update.error}</p>
        )}
      </div>
      {updateButton}
      {!readOnly && (
        <div className="relative flex shrink-0 items-center gap-3">
          {!plugin.withdrawn && (
            <SuggestionSwitch
              label={`Enable ${plugin.name}`}
              checked={plugin.enabled}
              disabled={toggleBusy}
              onChange={onToggle}
            />
          )}
          {/* A row with nothing in its menu keeps the ⋯ slot, so the switches stay in line. */}
          {!plugin.builtin &&
            (menu.length > 0 ? (
              <OverflowMenu items={menu} label={`More for ${plugin.name}`} />
            ) : (
              <span aria-hidden className="w-8 shrink-0" />
            ))}
        </div>
      )}
      <ChevronRight className="size-4 shrink-0 text-text-dim" strokeWidth={1.75} aria-hidden />
    </div>
  );
}
