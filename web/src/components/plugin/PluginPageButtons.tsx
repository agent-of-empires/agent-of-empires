import { useId, useLayoutEffect, useRef, type RefObject } from "react";
import type { PluginPage } from "../../lib/api";
import { countText } from "../../lib/countText";
import { usePagePlace } from "../../lib/pagePlace";
import { usePluginPages, usePluginUiEntries } from "../../lib/pluginUiContext";
import {
  inSidebar,
  listedPluginPages,
  pageCount,
  pageName,
  pageRowPath,
  pageRows,
  pluginPagePath,
  type PageRow,
} from "../../lib/pluginPages";
import { sessionRowChromeClass } from "../../lib/sessionRowChrome";
import { requestNavigate } from "../../lib/sessionRoute";
import { CornerCount } from "../CornerCount";
import { FoldChevron } from "../icons";
import { PluginIdentityIcon } from "../settings/PluginIdentityIcon";
import { COUNT_PILL, NAV_ROW, NAV_ROW_IDLE } from "../sidebar/styles";
import { usePersistedFlag } from "../usePersistedFlag";

/** An icon, a name and a count in a row, in the waiting colour while the count waits for you, as a waiting Session's
 *  title. */
function RowFace({
  icon,
  title,
  count,
  note,
  iconClass = "size-4",
}: {
  icon?: string | null;
  title: string;
  count: number;
  /** Shown in the count's place while there is none. */
  note?: string;
  iconClass?: string;
}) {
  return (
    <>
      <PluginIdentityIcon icon={icon} className={`${iconClass} ${count ? "text-status-waiting-text" : ""}`} />
      <span className={`truncate ${count ? "text-status-waiting-text font-semibold" : ""}`}>{title}</span>
      {count ? (
        <RowCount count={count} />
      ) : (
        note && <span className="ml-auto min-w-0 max-w-[50%] truncate text-text-muted">{note}</span>
      )}
    </>
  );
}

export function PageRowTitle({ page }: { page: PluginPage }) {
  return <RowFace icon={page.icon} title={page.title} count={pageCount(usePluginUiEntries(), page)?.count ?? 0} />;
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

/** The count at the end of a row, as a Group header counts what waits for you. Decorative: the row's name carries it. */
function RowCount({ count }: { count: number }) {
  return (
    // The tint's text is stepped for the sidebar's colour, so that lies under it on a hovered or open row too.
    <span
      aria-hidden="true"
      data-testid="plugin-page-count"
      className="ml-auto shrink-0 flex rounded-full bg-surface-950"
    >
      <span className={`${COUNT_PILL} font-mono bg-status-waiting-count text-status-waiting-count-text`}>
        {countText(count)}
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

/** How a page's row and the rows under it look beside a wide screen's page, and in a phone's drawer. */
interface RowLook {
  row: string;
  idle: string;
  icon: string;
  fold: string;
  indent: string;
}

const SIDEBAR_LOOK: RowLook = {
  row: NAV_ROW,
  idle: NAV_ROW_IDLE,
  icon: "size-4",
  fold: "size-8 rounded-md",
  indent: "pl-7",
};

const DRAWER_LOOK: RowLook = {
  row: "w-full h-11 shrink-0 px-2 flex items-center gap-3 rounded-xl text-[15px] cursor-pointer active:bg-surface-800 transition-colors",
  idle: "text-text-secondary",
  icon: "size-[18px]",
  fold: "size-11 rounded-xl",
  indent: "pl-9",
};

const rowClass = (look: RowLook, current: boolean) =>
  `${look.row} ${current ? sessionRowChromeClass(true, false) : look.idle}`;

/** A page's row, and under it the rows its pushed state lists, which the arrow folds away. */
function PageRowGroup({
  page,
  look,
  groupRef,
  buttonRef,
}: {
  page: PluginPage;
  look: RowLook;
  groupRef?: RefObject<HTMLDivElement | null>;
  buttonRef?: RefObject<HTMLButtonElement | null>;
}) {
  const entries = usePluginUiEntries();
  const place = usePagePlace();
  const rowsId = useId();
  const path = pluginPagePath(page);
  const [unfolded, toggle] = usePersistedFlag(`aoe-sidebar-page-rows-expanded:${path}`, true);
  const rows = pageRows(entries, page);
  const shown = unfolded ? rows : [];
  const open = window.location.pathname === path;
  const marked = open ? shown.find((row) => row.link === place) : undefined;
  // Each row says what waits in it; the page's own count stands for them once they are out of sight.
  const count = shown.some((row) => row.count) ? null : pageCount(entries, page);
  const name = count ? pageName(entries, page) : page.title;
  return (
    <div ref={groupRef} className="shrink-0 flex flex-col gap-0.5 max-md:gap-0">
      <div className="flex items-center">
        <div className="min-w-0 flex-1">
          <button
            ref={buttonRef}
            type="button"
            // In a phone's drawer navigating also closes it (App's navigate listener).
            onClick={() => requestNavigate(path)}
            className={rowClass(look, open && !marked)}
            aria-label={name !== page.title ? name : undefined}
            aria-current={open && !marked ? "page" : undefined}
            title={name !== page.title ? name : undefined}
          >
            <RowFace icon={page.icon} title={page.title} count={count?.count ?? 0} iconClass={look.icon} />
          </button>
        </div>
        {rows.length > 0 && (
          <button
            type="button"
            onClick={toggle}
            aria-label={`${page.title} rows`}
            aria-expanded={unfolded}
            aria-controls={rowsId}
            className={`${look.fold} shrink-0 flex items-center justify-center text-text-dim hover:text-text-secondary hover:bg-surface-800/60 cursor-pointer transition-colors focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-inset focus-visible:ring-brand-500`}
          >
            <FoldChevron className={`transition-transform duration-75 ${unfolded ? "" : "-rotate-90"}`} />
          </button>
        )}
      </div>
      {rows.length > 0 && (
        <div
          id={rowsId}
          role="group"
          aria-label={page.title}
          hidden={!unfolded}
          className="flex flex-col gap-0.5 max-md:gap-0"
        >
          {shown.map((row) => (
            <UnderRow key={row.link} page={page} row={row} look={look} current={row === marked} />
          ))}
        </div>
      )}
    </div>
  );
}

function UnderRow({
  page,
  row: { link, title, icon, count = 0, label },
  look,
  current,
}: {
  page: PluginPage;
  row: PageRow;
  look: RowLook;
  current: boolean;
}) {
  const words = label || (count ? String(count) : "");
  return (
    <button
      type="button"
      onClick={() => requestNavigate(pageRowPath(page, link))}
      className={`${rowClass(look, current)} ${look.indent}`}
      aria-label={words ? `${title}, ${words}` : undefined}
      aria-current={current ? "page" : undefined}
      title={words ? `${title}, ${words}` : title}
    >
      <RowFace icon={icon} title={title} count={count} note={label} iconClass={look.icon} />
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
  const groupRef = useRef<HTMLDivElement | null>(null);
  const buttonRef = useRef<HTMLButtonElement | null>(null);
  // Hiding the sidebar remounts this row. Blur before arming: the row, or one under it, would still hold focus, and
  // takeHandoff leaves a control that holds it. The header button takes the handoff in its layout effect, after this
  // cleanup.
  useLayoutEffect(() => {
    const el = groupRef.current ?? buttonRef.current;
    return () => {
      const held = document.activeElement;
      if (!el?.contains(held)) return;
      (held as HTMLElement).blur();
      armHandoff(path, "header");
    };
  }, [path, compact]);
  // Runs after the header button's unmount cleanup has armed this row.
  useLayoutEffect(() => {
    if (!visible) return;
    takeHandoff(path, "sidebar", buttonRef.current);
  }, [visible, path]);

  if (!compact) return <PageRowGroup page={page} look={SIDEBAR_LOOK} groupRef={groupRef} buttonRef={buttonRef} />;
  return (
    <button
      ref={buttonRef}
      type="button"
      onClick={() => requestNavigate(path)}
      className={`${rowClass(SIDEBAR_LOOK, current)} justify-center`}
      aria-label={name}
      aria-current={current ? "page" : undefined}
      title={name}
    >
      <PageIconCount page={page} waitingClass="text-status-waiting-text" />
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
      className={`max-md:hidden flex max-h-[35dvh] shrink-0 flex-col gap-0.5 overflow-y-auto border-t border-surface-700/40 pt-2 ${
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

/** A phone's drawer lists every plugin page above its footer controls. The rows scroll by themselves, so many pages
 *  leave room for the Sessions. */
export function PluginPageDrawerRows() {
  const pages = listedPluginPages(usePluginPages());

  if (!pages.length) return null;
  return (
    // Half the height less the drawer's other controls: six rows on a phone, one on the shortest screen.
    <nav
      aria-label="Plugin pages"
      className="flex max-h-[max(2.75rem,50dvh_-_9.5rem)] w-full flex-col overflow-y-auto overscroll-contain"
    >
      {pages.map((page) => (
        <PageRowGroup key={pluginPagePath(page)} page={page} look={DRAWER_LOOK} />
      ))}
    </nav>
  );
}
