import type { PluginUpdateStatus, PluginView } from "../../lib/api";
import { safeGetItem, safeSetItem } from "../../lib/safeStorage";

/** An update check's result for one plugin, with the version installed when it ran. */
export type CheckedUpdate = PluginUpdateStatus & { installed: string };

export interface UpdateCheck {
  at: number;
  updates: Record<string, CheckedUpdate>;
}

// This browser's last check, so the list shows it on the next visit. Not synced: each browser checks for itself.
const LAST_CHECK_KEY = "aoe-plugin-update-check";

export function loadUpdateCheck(): UpdateCheck | null {
  try {
    const stored = JSON.parse(safeGetItem(LAST_CHECK_KEY) ?? "null") as UpdateCheck | null;
    return typeof stored?.at === "number" && stored.updates && typeof stored.updates === "object" ? stored : null;
  } catch {
    return null;
  }
}

export function saveUpdateCheck(check: UpdateCheck): void {
  safeSetItem(LAST_CHECK_KEY, JSON.stringify(check));
}

/** The check's result for this plugin, unless it was reinstalled or changed version since the check ran. */
export function updateFor(plugin: PluginView, update: CheckedUpdate | undefined): CheckedUpdate | undefined {
  return update?.installed === plugin.version && update.source === plugin.source ? update : undefined;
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
