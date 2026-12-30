import type { PluginUpdateStatus, PluginView } from "../../lib/api";

/** The check's result only when the Daemon checked this same installation and source. */
export function updateFor(plugin: PluginView, update: PluginUpdateStatus | undefined): PluginUpdateStatus | undefined {
  return update &&
    plugin.installation_id != null &&
    update.installation_id === plugin.installation_id &&
    update.source === plugin.source
    ? update
    : undefined;
}

/** Splits the installed plugins into the user's own and AoE's built-in ones, and counts the updates for the user's. */
export function splitInstalled(plugins: PluginView[], updates: Record<string, PluginUpdateStatus>) {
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
