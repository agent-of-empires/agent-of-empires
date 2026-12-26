import type { PluginUpdateStatus, PluginView } from "../../lib/api";

/** An update check's result for one plugin, with the revision installed when it was read. */
export type CheckedUpdate = PluginUpdateStatus & { installed: string | null };

/** The check's result for this plugin, unless its source or installed revision changed since the check ran. */
export function updateFor(plugin: PluginView, update: CheckedUpdate | undefined): CheckedUpdate | undefined {
  return update && update.installed === plugin.revision && update.source === plugin.source ? update : undefined;
}

/** Splits the installed plugins into the user's own and AoE's built-in ones, and counts the updates for the user's. */
export function splitInstalled(plugins: PluginView[], updates: Record<string, CheckedUpdate>) {
  const yours = plugins.filter((p) => !p.builtin);
  return {
    yours,
    builtIn: plugins.filter((p) => p.builtin),
    updateCount: yours.filter((p) => updateFor(p, updates[p.id])?.needs_update).length,
  };
}

/** The repository page of a `gh:owner/repo` source, with any `@ref` dropped; null for any other source. */
export function githubUrl(source: string | null): string | null {
  const match = source?.match(/^gh:([\w.-]+)\/([\w.-]+?)(?:@.*)?$/);
  return match ? `https://github.com/${match[1]}/${match[2]}` : null;
}
