import type { PluginUpdateStatus, PluginView } from "../../lib/api";
import { safeGetItem, safeSetItem } from "../../lib/safeStorage";

/** An update check's result for one plugin, with the revision installed when it ran. */
export type CheckedUpdate = PluginUpdateStatus & { installed: string | null };

export interface UpdateCheck {
  at: number;
  /** Which check this was, counted across this browser's tabs. Absent in a result saved before the count. */
  seq?: number;
  updates: Record<string, CheckedUpdate>;
}

// This browser's last check, so the list shows it on the next visit. Not synced: each browser checks for itself.
const LAST_CHECK_KEY = "aoe-plugin-update-check";
const CHECKS_STARTED_KEY = "aoe-plugin-update-checks-started";
let checksStarted = 0;

/** Numbers a new check, counting across this browser's tabs, so results are ordered without trusting the clock. */
export function startUpdateCheck(): number {
  checksStarted = Math.max(checksStarted, Number(safeGetItem(CHECKS_STARTED_KEY)) || 0) + 1;
  safeSetItem(CHECKS_STARTED_KEY, String(checksStarted));
  return checksStarted;
}

export function loadUpdateCheck(): UpdateCheck | null {
  try {
    const stored = JSON.parse(safeGetItem(LAST_CHECK_KEY) ?? "null") as UpdateCheck | null;
    return typeof stored?.at === "number" && stored.updates && typeof stored.updates === "object" ? stored : null;
  } catch {
    return null;
  }
}

export function withoutHostBlockers(updates: UpdateCheck["updates"]): UpdateCheck["updates"] {
  return Object.values(updates).some((update) => update.reason)
    ? Object.fromEntries(Object.entries(updates).filter(([, update]) => !update.reason))
    : updates;
}

export function saveUpdateCheck(check: UpdateCheck): void {
  // A blocked result must not become an "up to date" verdict on a different host.
  safeSetItem(LAST_CHECK_KEY, JSON.stringify({ ...check, updates: withoutHostBlockers(check.updates) }));
}

/** The check's result for this plugin, unless its source, installed revision or featured pins changed since. */
export function updateFor(plugin: PluginView, update: CheckedUpdate | undefined): CheckedUpdate | undefined {
  return update &&
    update.installed === plugin.revision &&
    update.source === plugin.source &&
    update.featured_revision === plugin.featured_revision
    ? update
    : undefined;
}

export function hostUpgradeHint(update: PluginUpdateStatus | undefined): string | null {
  return update?.reason === "requires_newer_host"
    ? "A verified replacement needs a newer version of AoE. Upgrade AoE to install it."
    : null;
}

/** What replaces a withdrawn plugin, when its page has no button for it; null otherwise. */
export function withdrawnHint(update: PluginUpdateStatus | undefined, readOnly: boolean): string | null {
  const upgrade = hostUpgradeHint(update);
  if (upgrade) return upgrade;
  switch (update?.withdrawn) {
    case "no_replacement":
      return `There is no replacement yet.${readOnly ? "" : " Check again later, or uninstall it."}`;
    case "reinstall":
      return readOnly
        ? "An update can't replace it."
        : "To replace it, uninstall it and install it again from the Marketplace.";
    default:
      return null;
  }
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
