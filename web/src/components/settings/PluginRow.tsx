import { ChevronRight } from "lucide-react";

import type { PluginUpdateStatus, PluginView } from "../../lib/api";
import { BUTTON_SECONDARY_SM } from "../../lib/surfaces";
import { PluginBadges } from "./PluginBadges";
import { PluginIdentityIcon } from "./PluginIdentityIcon";
import { SuggestionSwitch } from "./suggestionsShared";

interface Props {
  plugin: PluginView;
  update: PluginUpdateStatus | undefined;
  readOnly: boolean;
  toggleBusy: boolean;
  updating: boolean;
  onOpen: () => void;
  onToggle: (enabled: boolean) => void;
  onUpdate: () => void;
}

/** One installed plugin in the list. The row opens the plugin's page; its switch and Update work from here too. */
export function PluginRow({ plugin, update, readOnly, toggleBusy, updating, onOpen, onToggle, onUpdate }: Props) {
  return (
    // The name's button covers the row, so all of it opens the page while each control keeps its own clicks.
    <div
      className="relative flex items-center gap-3 px-4 py-3 transition-colors hover:bg-surface-700/30"
      data-testid={`plugin-${plugin.id}`}
    >
      <PluginIdentityIcon
        icon={plugin.icon}
        iconAssetUrl={plugin.icon_asset_url}
        className="size-5 text-text-secondary"
        testId={`plugin-icon-${plugin.id}`}
      />
      <div className="min-w-0 flex-1">
        <div className="flex flex-wrap items-center gap-x-2 gap-y-1">
          <button
            type="button"
            className="cursor-pointer text-[15px] md:text-sm font-medium text-text-primary after:absolute after:inset-0"
            onClick={onOpen}
            data-testid={`plugin-open-${plugin.id}`}
          >
            {plugin.name}
          </button>
          <PluginBadges plugin={plugin} update={update} />
        </div>
        <p className="mt-0.5 truncate text-meta text-text-secondary">{plugin.description}</p>
        {update?.error && (
          <p className="mt-0.5 text-meta text-status-error-text">Update check failed: {update.error}</p>
        )}
      </div>
      {!readOnly && (
        <div className="relative flex shrink-0 items-center gap-3">
          {update?.needs_update && (
            <button
              type="button"
              className={`${BUTTON_SECONDARY_SM} max-md:hidden`}
              disabled={updating}
              onClick={onUpdate}
              data-testid={`plugin-update-${plugin.id}`}
            >
              {updating ? "Checking…" : "Update"}
            </button>
          )}
          <SuggestionSwitch
            label={`Enable ${plugin.name}`}
            checked={plugin.enabled}
            disabled={toggleBusy}
            onChange={onToggle}
          />
        </div>
      )}
      <ChevronRight className="size-4 shrink-0 text-text-dim" strokeWidth={1.75} aria-hidden />
    </div>
  );
}
