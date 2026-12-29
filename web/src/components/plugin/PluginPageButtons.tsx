import { useLayoutEffect, useRef } from "react";
import type { PluginPage } from "../../lib/api";
import { countText } from "../../lib/countText";
import { usePluginPages, usePluginUiEntries } from "../../lib/pluginUiContext";
import { inSidebar, listedPluginPages, pageCount, pageName, pluginPagePath } from "../../lib/pluginPages";
import { sessionRowChromeClass } from "../../lib/sessionRowChrome";
import { requestNavigate } from "../../lib/sessionRoute";
import { CornerCount } from "../CornerCount";
import { PluginIdentityIcon } from "../settings/PluginIdentityIcon";
import { COUNT_PILL, NAV_ROW, NAV_ROW_IDLE } from "../sidebar/styles";

/** A page's icon and name in a row, in the waiting colour while its count waits for you, as a waiting Session's title. */
export function PageRowTitle({ page, iconClass = "size-4" }: { page: PluginPage; iconClass?: string }) {
  const waiting = pageCount(usePluginUiEntries(), page) !== null;
  return (
    <>
      <PluginIdentityIcon icon={page.icon} className={`${iconClass} ${waiting ? "text-status-waiting-text" : ""}`} />
      <span className={`truncate ${waiting ? "text-status-waiting-text font-semibold" : ""}`}>{page.title}</span>
      <PageRowCount page={page} />
    </>
  );
}

/** The page's icon with its count on the corner, where a control shows no title. `waitingClass` is the waiting colour
 *  checked against that control's fill. */
function PageIconCount({ page, waitingClass }: { page: PluginPage; waitingClass: string }) {
  const count = pageCount(usePluginUiEntries(), page);
  return (
    <span className="relative">
      <PluginIdentityIcon icon={page.icon} className={`size-4 ${count ? waitingClass : ""}`} />
      {/* Within a 32px button's edge, where TopBarPluginStrip clips. */}
      <CornerCount count={count?.count ?? 0} testId="plugin-page-count" right="-right-2" waiting />
    </span>
  );
}

/** The page's count at the end of a row, as a Group header counts what waits for you. Decorative: the row's name
 *  carries it. */
export function PageRowCount({ page }: { page: PluginPage }) {
  const count = pageCount(usePluginUiEntries(), page);
  if (!count) return null;
  return (
    // The tint's text is stepped for the sidebar's colour, so that lies under it on a hovered or open row too.
    <span
      aria-hidden="true"
      data-testid="plugin-page-count"
      className="ml-auto shrink-0 flex rounded-full bg-surface-950"
    >
      <span className={`${COUNT_PILL} font-mono bg-status-waiting-count text-status-waiting-count-text`}>
        {countText(count.count)}
      </span>
    </span>
  );
}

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

/** True when it moved focus to `el`, or tried to: a hidden `el` cannot take it. */
function takeHandoff(path: string, to: HandoffTarget, el: HTMLButtonElement | null) {
  if (!el || focusHandoff?.path !== path || focusHandoff.to !== to) return false;
  focusHandoff = null;
  // Only fills focus the unmounted control lost; never takes it from where the user has since put it.
  if (document.activeElement !== document.body && document.activeElement !== null) return false;
  el.focus();
  return true;
}

/** A plugin page's TopBar button, marked while its page is open. `onFocusMissed` runs when the sidebar handed it
 *  focus it could not take. */
export function PluginPageButton({
  page,
  current,
  onFocusMissed,
}: {
  page: PluginPage;
  current: boolean;
  onFocusMissed?: (el: HTMLButtonElement) => void;
}) {
  const path = pluginPagePath(page);
  const name = pageName(usePluginUiEntries(), page);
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
    const el = ref.current;
    if (el && takeHandoff(path, "header", el) && document.activeElement !== el) onFocusMissed?.(el);
  }, [path]); // eslint-disable-line react-hooks/exhaustive-deps

  return (
    <button
      ref={ref}
      type="button"
      onClick={() => requestNavigate(path)}
      className={`w-8 h-8 shrink-0 flex items-center justify-center rounded-md max-md:rounded-full cursor-pointer transition-colors ${
        current
          ? "text-text-primary bg-surface-700/60"
          : "text-text-muted hover:text-text-secondary hover:bg-surface-700/50"
      }`}
      aria-label={name}
      aria-current={current ? "page" : undefined}
      title={name}
    >
      <PageIconCount page={page} waitingClass="text-status-waiting-badge-text" />
    </button>
  );
}

function SidebarPageRow({
  page,
  compact,
  current,
  visible,
}: {
  page: PluginPage;
  compact: boolean;
  current: boolean;
  visible: boolean;
}) {
  const path = pluginPagePath(page);
  const name = pageName(usePluginUiEntries(), page);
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
  }, [visible, path]);

  return (
    <button
      ref={ref}
      type="button"
      onClick={() => requestNavigate(path)}
      className={`${NAV_ROW} ${current ? sessionRowChromeClass(true, false) : NAV_ROW_IDLE} ${compact ? "justify-center" : ""}`}
      aria-label={compact || name !== page.title ? name : undefined}
      aria-current={current ? "page" : undefined}
      title={compact || name !== page.title ? name : undefined}
    >
      {compact ? <PageIconCount page={page} waitingClass="text-status-waiting-text" /> : <PageRowTitle page={page} />}
    </button>
  );
}

/** A wide screen's sidebar rows for pages placed there, pinned above its footer as in a phone's drawer; icon only on
 *  the compact rail. */
export function PluginPageSidebarRows({
  compact,
  visible = true,
}: {
  compact: boolean;
  /** False while the sidebar column is collapsed. The key changes, so a focused row remounts and hands focus to its header button. */
  visible?: boolean;
}) {
  const pages = listedPluginPages(usePluginPages()).filter(inSidebar);
  const pathname = window.location.pathname;

  if (!pages.length) return null;
  return (
    <nav
      aria-label="Plugin pages"
      className={`max-md:hidden flex max-h-[30dvh] shrink-0 flex-col gap-0.5 overflow-y-auto border-t border-surface-700/40 pt-2 ${
        compact ? "px-1" : "px-2"
      }`}
    >
      {pages.map((page) => {
        const path = pluginPagePath(page);
        return (
          <SidebarPageRow
            // Visibility is in the key so hiding remounts the row and its cleanup can hand focus to the header button.
            key={`${path}:${visible ? "open" : "closed"}`}
            page={page}
            compact={compact}
            current={pathname === path}
            visible={visible}
          />
        );
      })}
    </nav>
  );
}

function DrawerPageRow({ page }: { page: PluginPage }) {
  const path = pluginPagePath(page);
  const current = window.location.pathname === path;
  const name = pageName(usePluginUiEntries(), page);
  return (
    <button
      type="button"
      // Navigating closes the drawer (App's navigate listener).
      onClick={() => requestNavigate(path)}
      className={`w-full h-11 shrink-0 px-2 flex items-center gap-3 rounded-xl text-[15px] cursor-pointer active:bg-surface-800 transition-colors ${
        current ? sessionRowChromeClass(true, false) : "text-text-secondary"
      }`}
      aria-label={name !== page.title ? name : undefined}
      aria-current={current ? "page" : undefined}
    >
      <PageRowTitle page={page} iconClass="size-[18px]" />
    </button>
  );
}

/** A phone's drawer lists every plugin page above its footer controls. The rows scroll by themselves, so many pages
 *  leave room for the Sessions. */
export function PluginPageDrawerRows() {
  const pages = listedPluginPages(usePluginPages());

  if (!pages.length) return null;
  return (
    // 3rem less than its share, for the server switcher under it.
    <nav
      aria-label="Plugin pages"
      className="flex max-h-[max(2.75rem,30dvh_-_3rem)] w-full flex-col overflow-y-auto overscroll-contain"
    >
      {pages.map((page) => (
        <DrawerPageRow key={pluginPagePath(page)} page={page} />
      ))}
    </nav>
  );
}
