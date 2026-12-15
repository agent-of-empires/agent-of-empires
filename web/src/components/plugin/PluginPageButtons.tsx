import { useEffect, useLayoutEffect, useRef } from "react";
import { useLocation } from "react-router-dom";
import type { PluginPage } from "../../lib/api";
import { usePluginPages } from "../../lib/pluginUiContext";
import { pluginPagePath } from "../../lib/pluginPages";
import { sessionRowChromeClass } from "../../lib/sessionRowChrome";
import { requestNavigate } from "../../lib/sessionRoute";
import { PluginIdentityIcon } from "../settings/PluginIdentityIcon";

const inSidebar = (page: PluginPage) => page.placement === "sidebar";

/** Idle color for a sidebar action row. The open page replaces it with the session row's active fill. */
export const sidebarRowIdleClass = "text-text-secondary hover:bg-surface-800 hover:text-text-primary";

type HandoffTarget = "header" | "sidebar";

// The sidebar row and its header button exchange focus when the sidebar hides or shows. Opening the page leaves
// the row mounted, so that click does not move focus.
let focusHandoff: { path: string; to: HandoffTarget } | null = null;

function armHandoff(path: string, to: HandoffTarget) {
  const handoff = { path, to };
  focusHandoff = handoff;
  // Unclaimed by the end of this commit means the other control did not mount.
  queueMicrotask(() => {
    if (focusHandoff === handoff) focusHandoff = null;
  });
}

function takeHandoff(path: string, to: HandoffTarget, el: HTMLButtonElement | null) {
  if (!el || focusHandoff?.path !== path || focusHandoff.to !== to) return;
  focusHandoff = null;
  // Only fills focus the unmounted control lost; never takes it from where the user has since put it.
  if (document.activeElement === document.body || document.activeElement === null) el.focus();
}

function focusedPageControl(): { path: string; place: HandoffTarget } | null {
  const el = document.activeElement;
  if (!(el instanceof HTMLElement)) return null;
  const path = el.dataset.pluginPagePath;
  const place = el.dataset.pluginPagePlace;
  if (!path || (place !== "header" && place !== "sidebar")) return null;
  return { path, place };
}

// A press on the sidebar toggle focuses the toggle before the row unmounts, so the row cannot see that it held
// focus. Remember the page control from pointerdown; the control that mounts takes it in this commit.
let toggleFrom: { path: string; to: HandoffTarget; gesture: number } | null = null;
let toggleGesture = 0;

function noteSidebarTogglePointerDown(target: EventTarget | null) {
  if (!(target instanceof Element)) return;
  const label = target.closest("button")?.getAttribute("aria-label") ?? "";
  if (label !== "Toggle sidebar" && !label.startsWith("Toggle sidebar,")) return;
  const gesture = ++toggleGesture;
  const control = focusedPageControl();
  toggleFrom = control ? { path: control.path, to: control.place === "sidebar" ? "header" : "sidebar", gesture } : null;
  // A press that never clicks must not hand focus off on a later render.
  requestAnimationFrame(() => {
    if (toggleFrom?.gesture === gesture) toggleFrom = null;
  });
}

function takeToggleHandoff(path: string, to: HandoffTarget, el: HTMLButtonElement | null) {
  if (!el || toggleFrom?.path !== path || toggleFrom.to !== to) return;
  toggleFrom = null;
  el.focus();
}

function PageButton({ page, current }: { page: PluginPage; current: boolean }) {
  const path = pluginPagePath(page);
  const sidebarPage = inSidebar(page);
  const ref = useRef<HTMLButtonElement | null>(null);
  // Showing the sidebar removes this button in the same commit the row is there to take focus.
  useLayoutEffect(() => {
    const el = ref.current;
    return () => {
      if (!sidebarPage || !el || document.activeElement !== el) return;
      armHandoff(path, "sidebar");
    };
  }, [path, sidebarPage]);
  // After the row arms a handoff in this commit. A ref would run too early, before the row's.
  useLayoutEffect(() => {
    if (!current) return;
    takeHandoff(path, "header", ref.current);
    takeToggleHandoff(path, "header", ref.current);
  }, [current, path]);

  return (
    <button
      ref={ref}
      data-plugin-page-path={path}
      data-plugin-page-place="header"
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

/** One TopBar button per header page, beside the palette pill. Sidebar pages join them while the sidebar is hidden. */
export function PluginPageButtons({ sidebarVisible }: { sidebarVisible: boolean }) {
  const pages = usePluginPages()?.filter((page) => !sidebarVisible || !inSidebar(page));
  const { pathname } = useLocation();
  // Capture runs before the toggle takes focus, while the page control still holds it.
  useEffect(() => {
    const onPointerDown = (event: PointerEvent) => noteSidebarTogglePointerDown(event.target);
    document.addEventListener("pointerdown", onPointerDown, true);
    return () => document.removeEventListener("pointerdown", onPointerDown, true);
  }, []);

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

function SidebarPageRow({
  page,
  compact,
  rowClass,
  current,
  visible,
}: {
  page: PluginPage;
  compact: boolean;
  rowClass: string;
  current: boolean;
  visible: boolean;
}) {
  const path = pluginPagePath(page);
  const ref = useRef<HTMLButtonElement | null>(null);
  // Hiding the sidebar remounts this row. Blur before arming: the row would still hold focus, and takeHandoff
  // leaves a control that holds it. The header button takes the handoff in its layout effect, after this cleanup.
  useLayoutEffect(() => {
    const el = ref.current;
    return () => {
      if (!el || document.activeElement !== el) return;
      el.blur();
      armHandoff(path, "header");
    };
  }, [path]);
  // Runs after the header button's unmount cleanup has armed this row.
  useLayoutEffect(() => {
    if (!visible) return;
    takeHandoff(path, "sidebar", ref.current);
    takeToggleHandoff(path, "sidebar", ref.current);
  }, [visible, path]);

  return (
    <button
      ref={ref}
      type="button"
      data-plugin-page-path={path}
      data-plugin-page-place="sidebar"
      onClick={() => requestNavigate(path)}
      className={`${rowClass} ${current ? sessionRowChromeClass(true, false) : sidebarRowIdleClass} ${compact ? "justify-center" : ""}`}
      aria-label={compact ? page.title : undefined}
      aria-current={current ? "page" : undefined}
      title={compact ? page.title : undefined}
    >
      <PluginIdentityIcon icon={page.icon} />
      {!compact && <span className="truncate">{page.title}</span>}
    </button>
  );
}

/** A wide screen's sidebar rows for pages placed there, in the sidebar's actions; icon only on the compact rail. */
export function PluginPageSidebarRows({
  compact,
  rowClass,
  visible = true,
}: {
  compact: boolean;
  rowClass: string;
  /** False while the sidebar column is collapsed. The key changes, so a focused row remounts and hands focus to its header button. */
  visible?: boolean;
}) {
  const pages = usePluginPages()?.filter(inSidebar);
  const pathname = window.location.pathname;

  if (!pages?.length) return null;
  return pages.map((page) => {
    const path = pluginPagePath(page);
    return (
      <SidebarPageRow
        // Visibility is in the key so hiding remounts the row and its cleanup can hand focus to the header button.
        key={`${path}:${visible ? "open" : "closed"}`}
        page={page}
        compact={compact}
        rowClass={rowClass}
        current={pathname === path}
        visible={visible}
      />
    );
  });
}

/** A phone's drawer lists the plugin pages above its footer controls, in place of the TopBar's buttons. */
export function PluginPageDrawerRows() {
  const pages = usePluginPages();
  const pathname = window.location.pathname;

  if (!pages?.length) return null;
  return (
    <nav aria-label="Plugin pages" className="flex w-full flex-col">
      {pages.map((page) => {
        const path = pluginPagePath(page);
        const current = pathname === path;
        return (
          <button
            key={path}
            type="button"
            // Navigating closes the drawer (App's navigate listener).
            onClick={() => requestNavigate(path)}
            className={`w-full h-11 px-2 flex items-center gap-3 rounded-xl text-[15px] cursor-pointer active:bg-surface-800 transition-colors ${
              current ? sessionRowChromeClass(true, false) : "text-text-secondary"
            }`}
            aria-current={current ? "page" : undefined}
          >
            <PluginIdentityIcon icon={page.icon} className="size-[18px]" />
            <span className="truncate">{page.title}</span>
          </button>
        );
      })}
    </nav>
  );
}
