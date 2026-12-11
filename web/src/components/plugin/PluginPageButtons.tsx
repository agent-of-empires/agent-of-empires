import { useLocation } from "react-router-dom";
import { usePluginPages } from "../../lib/pluginUiContext";
import { pluginPagePath } from "../../lib/pluginPages";
import { requestNavigate } from "../../lib/sessionRoute";
import { PluginIdentityIcon } from "../settings/PluginIdentityIcon";

/** One TopBar button per plugin page, beside the palette pill; absent until a plugin declares one. */
export function PluginPageButtons() {
  const pages = usePluginPages();
  const { pathname } = useLocation();

  if (!pages?.length) return null;
  // Bounded and scrollable, so many pages never push the palette pill out of the header.
  return (
    <div className="flex shrink-0 max-w-[40%] items-center gap-1 overflow-x-auto">
      {pages.map((page) => {
        const path = pluginPagePath(page);
        const current = pathname === path;
        return (
          <button
            key={path}
            onClick={() => requestNavigate(path)}
            className={`w-8 h-8 shrink-0 flex items-center justify-center rounded-md cursor-pointer transition-colors ${
              current
                ? "text-text-primary bg-surface-700/60"
                : "text-text-muted hover:text-text-secondary hover:bg-surface-700/50"
            }`}
            aria-label={page.title}
            aria-current={current ? "page" : undefined}
            title={page.title}
          >
            <PluginIdentityIcon icon={page.icon} />
          </button>
        );
      })}
    </div>
  );
}

/** A phone's drawer lists the plugin pages above its footer controls, in place of the TopBar's buttons. */
export function PluginPageDrawerRows() {
  const pages = usePluginPages();

  if (!pages?.length) return null;
  return (
    <nav aria-label="Plugin pages" className="flex w-full flex-col">
      {pages.map((page) => {
        const path = pluginPagePath(page);
        return (
          <button
            key={path}
            type="button"
            // Navigating closes the drawer (App's navigate listener).
            onClick={() => requestNavigate(path)}
            className="w-full h-11 px-2 flex items-center gap-3 rounded-xl text-[15px] text-text-secondary cursor-pointer active:bg-surface-800 transition-colors"
          >
            <PluginIdentityIcon icon={page.icon} className="size-[18px]" />
            <span className="truncate">{page.title}</span>
          </button>
        );
      })}
    </nav>
  );
}
