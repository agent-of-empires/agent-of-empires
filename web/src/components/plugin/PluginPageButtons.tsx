import { useLocation } from "react-router-dom";
import type { PluginPage } from "../../lib/api";
import { usePluginPages } from "../../lib/pluginUiContext";
import { pluginPagePath } from "../../lib/pluginPages";
import { requestNavigate } from "../../lib/sessionRoute";
import { PluginIdentityIcon } from "../settings/PluginIdentityIcon";

const inSidebar = (page: PluginPage) => page.placement === "sidebar";

// Opening a page unmounts the sidebar row that opened it, and the page's TopBar button mounts in its place.
let focusHandoff: string | null = null;

function takeHandoff(path: string, current: boolean, el: HTMLButtonElement | null) {
  if (!el || !current || focusHandoff !== path) return;
  focusHandoff = null;
  // Only fills focus the unmounted row lost; never takes it from where the user has since put it.
  if (document.activeElement === document.body || document.activeElement === null) el.focus();
}

/** One TopBar button per header page, beside the palette pill. Sidebar pages join them while the sidebar is hidden,
 *  so none is left only in the palette. */
export function PluginPageButtons({ sidebarVisible }: { sidebarVisible: boolean }) {
  const pages = usePluginPages()?.filter((page) => !sidebarVisible || !inSidebar(page));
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
            ref={(el) => takeHandoff(path, current, el)}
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

/** A wide screen's sidebar rows for pages placed there, in the sidebar's actions; icon only on the compact rail. */
export function PluginPageSidebarRows({ compact, rowClass }: { compact: boolean; rowClass: string }) {
  const pages = usePluginPages()?.filter(inSidebar);

  if (!pages?.length) return null;
  return pages.map((page) => {
    const path = pluginPagePath(page);
    return (
      <button
        key={path}
        type="button"
        onClick={(event) => {
          // Owed only when the row held focus: a mouse click in Safari never focuses it.
          focusHandoff = document.activeElement === event.currentTarget ? path : null;
          requestNavigate(path);
          // The router moves the URL synchronously, so an unchanged one means the navigation was refused.
          if (window.location.pathname !== path) focusHandoff = null;
        }}
        className={`${rowClass} ${compact ? "justify-center" : ""}`}
        aria-label={compact ? page.title : undefined}
        title={compact ? page.title : undefined}
      >
        <PluginIdentityIcon icon={page.icon} />
        {!compact && <span className="truncate">{page.title}</span>}
      </button>
    );
  });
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
