import { useState, type ReactNode } from "react";

import type { PluginUpdateStatus, PluginView } from "../../lib/api";
import { BUTTON_DANGER_GHOST_SM, BUTTON_INLINE, BUTTON_SECONDARY_SM, CARD, ROWS } from "../../lib/surfaces";
import { Notice, PanelMessage } from "../panelParts";
import { PluginBadges } from "./PluginBadges";
import { PluginIdentityIcon } from "./PluginIdentityIcon";
import { hostUpgradeHint, withdrawnHint } from "./installedPlugins";
import { SettingsFoldsOutlet } from "./SettingsFolds";
import { SettingsGroup } from "./SettingsGroup";
import { SuggestionSwitch } from "./suggestionsShared";
import { uniqueSlots } from "./uniqueSlots";

interface Props {
  plugin: PluginView;
  update: PluginUpdateStatus | undefined;
  readOnly: boolean;
  toggleBusy: boolean;
  updating: boolean;
  checking: boolean;
  /** The settings rows, null when the plugin has none to show now; undefined leaves the section out. */
  settings?: ReactNode;
  onToggle: (enabled: boolean) => void;
  onCheckUpdate: () => void;
  onUpdate: () => void;
  onUninstall: (opener: HTMLElement) => void;
  onOpenDetail: () => void;
}

/** Why a plugin's page shows no settings. */
function noSettings({ name, enabled, needs_reapproval, withdrawn }: PluginView): string {
  if (withdrawn) return `${name} doesn't run, so it has no settings to show.`;
  if (needs_reapproval) return `Approve ${name} to see its settings.`;
  return enabled ? `${name} has no settings.` : `Turn ${name} on to see its settings.`;
}

/** One plugin by itself: what it is and what waits on the user, its settings, then its access and its version. */
export function PluginPage({
  plugin,
  update,
  readOnly,
  toggleBusy,
  updating,
  checking,
  settings,
  onToggle,
  onCheckUpdate,
  onUpdate,
  onUninstall,
  onOpenDetail,
}: Props) {
  const slots = uniqueSlots(plugin.ui_contributions ?? []);
  const external = !plugin.builtin && !!plugin.source;
  const hint = plugin.withdrawn ? withdrawnHint(update, readOnly) : hostUpgradeHint(update);
  return (
    <div className="space-y-6" data-testid={`plugin-page-${plugin.id}`}>
      <div className={`${CARD} flex items-start gap-3 py-3.5`}>
        <PluginIdentityIcon
          icon={plugin.icon}
          iconAssetUrl={plugin.icon_asset_url}
          className="mt-px size-5 text-text-secondary"
          testId={`plugin-icon-${plugin.id}`}
        />
        <div className="min-w-0 flex-1 space-y-1.5">
          <div className="flex flex-wrap items-center gap-2">
            <PluginBadges plugin={plugin} update={update} />
          </div>
          <Description text={plugin.description} />
        </div>
        {!readOnly && !plugin.withdrawn && (
          <SuggestionSwitch
            label={`Enable ${plugin.name}`}
            checked={plugin.enabled}
            disabled={toggleBusy}
            onChange={onToggle}
          />
        )}
      </div>

      {plugin.withdrawn && (
        <Notice tone="warning" title="This version was withdrawn">
          <p>
            AoE no longer loads {plugin.name} {plugin.version}.
            {hint
              ? ` ${hint}`
              : !readOnly && ` ${update?.needs_update ? "Update it" : "Check for updates"} below, or uninstall it.`}
          </p>
        </Notice>
      )}
      {!plugin.withdrawn && hint && (
        <Notice tone="warning" title="Plugin update unavailable on this host">
          <p>{hint}</p>
        </Notice>
      )}
      {plugin.needs_reapproval && (
        <Notice tone="warning" title="Needs your approval before it runs">
          <p>
            In a terminal, run <code>aoe plugin update {plugin.id}</code>. It lists what {plugin.name} can do and asks,
            then reinstalls it from its source.
          </p>
        </Notice>
      )}

      {settings ??
        (settings === null && (
          <SettingsGroup title="Settings" testId="plugin-page-settings">
            <PanelMessage className="px-1">{noSettings(plugin)}</PanelMessage>
          </SettingsGroup>
        ))}
      <SettingsFoldsOutlet />

      <SettingsGroup title="About">
        <dl className={`${CARD} ${ROWS} text-[13px] md:text-body`}>
          <Line label="Version">
            <span className="min-w-0 break-words">
              {update?.needs_update ? `${update.current} → ${update.available ?? "modified"}` : plugin.version}
            </span>
            {external &&
              !readOnly &&
              (update?.needs_update ? (
                <button
                  type="button"
                  className={BUTTON_SECONDARY_SM}
                  disabled={updating}
                  onClick={onUpdate}
                  data-testid={`plugin-update-${plugin.id}`}
                >
                  {updating ? "Checking…" : "Update"}
                </button>
              ) : (
                <button type="button" className={BUTTON_INLINE} disabled={checking} onClick={onCheckUpdate}>
                  {checking
                    ? "Checking…"
                    : update && !update.error && !update.reason && !update.withdrawn && !plugin.withdrawn
                      ? "Up to date"
                      : "Check for updates"}
                </button>
              ))}
          </Line>
          {update?.error && (
            <p className="py-3 text-meta text-status-error-text">Update check failed: {update.error}</p>
          )}
          {plugin.source && (
            <Line label="Source">
              <span className="min-w-0 break-all">{plugin.source}</span>
              <button type="button" className={BUTTON_INLINE} onClick={onOpenDetail} data-testid="plugin-page-details">
                Details
              </button>
            </Line>
          )}
          {plugin.capabilities.length > 0 && (
            <Line label="Can use">
              <span>
                {plugin.capabilities.join(", ")}
                {plugin.granted ? "" : " (not granted)"}
              </span>
            </Line>
          )}
          {slots && (
            <Line label="Adds">
              <span>{slots}</span>
            </Line>
          )}
        </dl>
        {external && !readOnly && (
          <button
            type="button"
            className={BUTTON_DANGER_GHOST_SM}
            onClick={(e) => onUninstall(e.currentTarget)}
            data-testid={`plugin-uninstall-${plugin.id}`}
          >
            Uninstall {plugin.name}
          </button>
        )}
      </SettingsGroup>
    </div>
  );
}

/** Past about two lines a description folds, so the settings stay near the top. */
function Description({ text }: { text: string }) {
  const [open, setOpen] = useState(text.length <= 160);
  return (
    <p className="text-[13px] md:text-body leading-normal text-text-secondary">
      <span className={open ? undefined : "line-clamp-2"}>{text}</span>
      {!open && (
        <button
          type="button"
          onClick={() => setOpen(true)}
          className="cursor-pointer font-medium text-text-primary hover:underline max-md:py-2"
        >
          More
        </button>
      )}
    </p>
  );
}

function Line({ label, children }: { label: string; children: ReactNode }) {
  return (
    <div className="flex items-baseline gap-4 py-3">
      <dt className="w-20 shrink-0 text-text-primary">{label}</dt>
      <dd className="flex min-w-0 flex-1 flex-wrap items-center justify-between gap-x-3 gap-y-2 text-text-secondary">
        {children}
      </dd>
    </div>
  );
}
