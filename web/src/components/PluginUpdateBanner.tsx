import { Link } from "react-router-dom";

import type { PluginUpdateNotice } from "../lib/api";

/** Top-of-app banner naming the plugins with an update; installing stays in Settings. */
export function PluginUpdateBanner({ updates, onDismiss }: { updates: PluginUpdateNotice[]; onDismiss: () => void }) {
  const names = updates.map((u) => u.id).join(", ");
  return (
    <div
      role="status"
      aria-label={`Plugin updates available: ${names}`}
      className="relative bg-brand-600/10 border-b border-brand-600/30 py-2 pl-4 pr-12 sm:px-12 flex justify-center text-xs md:text-meta text-brand-300 animate-fade-in"
    >
      <div className="flex min-w-0 flex-wrap items-center gap-x-2 gap-y-1.5 max-sm:w-full">
        <span>
          Plugin updates available: <span className="font-mono text-brand-200">{names}</span>
        </span>
        <Link to="/settings/plugins" className="inline-flex min-h-8 items-center underline hover:text-brand-200">
          Review
        </Link>
      </div>
      <button
        type="button"
        onClick={onDismiss}
        aria-label="Dismiss plugin update notice"
        className="absolute right-2 top-2 flex h-8 w-8 items-center justify-center text-text-subtle hover:text-text-primary cursor-pointer text-base leading-none"
      >
        &times;
      </button>
    </div>
  );
}
