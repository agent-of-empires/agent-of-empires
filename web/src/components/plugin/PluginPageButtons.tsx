import { useLayoutEffect, useRef } from "react";
import { useLocation } from "react-router-dom";
import type { PluginPage } from "../../lib/api";
import { usePluginPages } from "../../lib/pluginUiContext";
import { pluginPagePath } from "../../lib/pluginPages";
import { requestNavigate } from "../../lib/sessionRoute";
import { PluginIdentityIcon } from "../settings/PluginIdentityIcon";

const inSidebar = (page: PluginPage) => page.placement === "sidebar";

type HandoffTarget = "header" | "sidebar";

// A sidebar page's row and its TopBar button swap places as the page opens and closes, unmounting whichever held focus.
let focusHandoff: { path: string; to: HandoffTarget } | null = null;

function takeHandoff(path: string, to: HandoffTarget, el: HTMLButtonElement | null) {
  if (!el || focusHandoff?.path !== path || focusHandoff.to !== to) return;
  focusHandoff = null;
  // Only fills focus the unmounted control lost; never takes it from where the user has since put it.
  if (document.activeElement === document.body || document.activeElement === null) el.focus();
}

function PageButton({ page, current }: { page: PluginPage; current: boolean }) {
  const path = pluginPagePath(page);
  const sidebarPage = inSidebar(page);
  const ref = useRef<HTMLButtonElement | null>(null);
  // Closing the page brings its sidebar row back in the same commit that removes this button.
  useLayoutEffect(() => {
    const el = ref.current;
    return () => {
      if (!sidebarPage || !el || document.activeElement !== el) return;
      const handoff = { path, to: "sidebar" as const };
      focusHandoff = handoff;
      // Unclaimed by the end of that commit means no row came back to take it.
      queueMicrotask(() => {
        if (focusHandoff === handoff) focusHandoff = null;
      });
    };
  }, [path, sidebarPage]);

  return (
    <button
      ref={(el) => {
        ref.current = el;
        if (current) takeHandoff(path, "header", el);
      }}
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
      {pages.map((page) => (
        <PageButton key={pluginPagePath(page)} page={page} current={pathname === pluginPagePath(page)} />
      ))}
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
        ref={(el) => takeHandoff(path, "sidebar", el)}
        type="button"
        onClick={(event) => {
          // Owed only when the row held focus: a mouse click in Safari never focuses it.
          focusHandoff = document.activeElement === event.currentTarget ? { path, to: "header" } : null;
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
