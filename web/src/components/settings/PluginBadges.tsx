import type { PluginUpdateStatus, PluginView } from "../../lib/api";

/** A plugin's short status badge. */
export const PILL = "rounded px-1.5 py-0.5 font-mono text-[11px] md:text-meta leading-4";
const ACCENT = `${PILL} bg-accent-500/20 text-accent-500`;
// The tint is mixed into an opaque surface, so a hovered or raised card behind it can't lower the text's contrast.
export const WARNING_PILL = `${PILL} bg-[color-mix(in_srgb,var(--color-status-warning)_15%,var(--color-surface-900))] text-status-warning-text`;

/** A plugin's version, who vouches for it, and what waits on the user. */
export function PluginBadges({ plugin, update }: { plugin: PluginView; update: PluginUpdateStatus | undefined }) {
  return (
    <>
      <span className="font-mono text-[12px] md:text-meta text-text-dim">v{plugin.version}</span>
      <span
        className={plugin.validation === "dev" ? WARNING_PILL : ACCENT}
        data-testid={`plugin-validation-${plugin.id}`}
      >
        {plugin.validation}
      </span>
      {plugin.needs_reapproval && (
        <span className={WARNING_PILL} data-testid={`plugin-needs-approval-${plugin.id}`}>
          needs approval
        </span>
      )}
      {update?.needs_update && (
        <span className={ACCENT} data-testid={`plugin-update-available-${plugin.id}`}>
          update available
        </span>
      )}
    </>
  );
}
