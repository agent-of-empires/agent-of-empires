// Host-rendered plugin UI slots. The host ships typed display state; no plugin
// code runs here. Pane bodies live in PluginPane; sort-key and filter-facet are
// rendered by the sidebar.

import { useRef, useState } from "react";
import { ArrowUpRight } from "lucide-react";

import { invokePluginAction, type PluginUiEntry } from "../../lib/api";
import { usePluginUiEntries, usePluginUiPoke } from "../../lib/pluginUiContext";
import {
  byOrder,
  chipEntries,
  entryKey,
  entryText,
  entryTone,
  globalEntries,
  lucideIcon,
  payloadStr,
  sessionEntries,
  toneClasses,
  toneTextClass,
} from "../../lib/pluginUi";
import { CARD, MENU_HEADING_TEXT, MENU_OPTION_ROW } from "../../lib/surfaces";
import { PluginPaneBody } from "./PluginPane";

// A plugin's tone tints the card, so it keeps CARD's shape and edge without its fill.
const TONED_CARD = "rounded-xl max-md:rounded-2xl border border-surface-700/50 shadow-md px-4 py-3";
import { BadgeChip, BadgeItems, Spinner } from "./SlotChrome";
import { objectList, pluginLinkProps, renderIcon, safeHref } from "./slotPayload";

export interface ComposerActionSnapshot {
  text: string;
  selectionStart: number;
  selectionEnd: number;
}

/** An entry is a single badge or an `items` list; `items: []` clears it. */
export function EntryBadge({ entry }: { entry: PluginUiEntry }) {
  const items = objectList(entry.payload, "items");
  return items ? (
    <BadgeItems items={items} slot={entry.slot} pluginId={entry.plugin_id} stateKey={entryKey(entry)} />
  ) : (
    <BadgeChip item={entry.payload} slot={entry.slot} pluginId={entry.plugin_id} />
  );
}

export function PluginHeaderStartSegments() {
  return chipEntries(usePluginUiEntries(), "header-start").map((e) => <EntryBadge key={entryKey(e)} entry={e} />);
}

export function PluginRowBadges({ sessionId }: { sessionId: string }) {
  return sessionEntries(usePluginUiEntries(), "row-badge", sessionId).map((e) => (
    <EntryBadge key={entryKey(e)} entry={e} />
  ));
}

export function PluginRowColumn({ sessionId }: { sessionId: string }) {
  const entries = sessionEntries(usePluginUiEntries(), "row-column", sessionId);
  if (entries.length === 0) return null;
  return (
    <span className="ml-auto flex shrink-0 items-center gap-1.5">
      {entries.map((e) => {
        const text = entryText(e);
        if (!text) return null;
        const href = safeHref(payloadStr(e, "href"));
        const className = `max-w-32 truncate font-mono text-[11px] md:text-meta ${toneTextClass(entryTone(e))}${href ? " hover:underline" : ""}`;
        if (!href) {
          return (
            <span
              key={entryKey(e)}
              className={className}
              title={payloadStr(e, "tooltip") || text}
              data-plugin-slot="row-column"
              data-plugin-id={e.plugin_id}
            >
              {text}
            </span>
          );
        }
        const linkProps = pluginLinkProps(href);
        return (
          <a
            key={entryKey(e)}
            className={className}
            title={payloadStr(e, "tooltip") || text}
            data-plugin-slot="row-column"
            data-plugin-id={e.plugin_id}
            data-testid="plugin-row-column-link"
            {...linkProps}
            onClick={(ev) => {
              ev.stopPropagation();
              linkProps.onClick(ev);
            }}
          >
            {text}
          </a>
        );
      })}
    </span>
  );
}

/** Badges plus the right-anchored column on their own line under the session
 *  name, so a narrow sidebar cannot squeeze them; nothing when both are empty. */
export function PluginRowLine({ sessionId }: { sessionId: string }) {
  const entries = usePluginUiEntries();
  if (
    sessionEntries(entries, "row-badge", sessionId).length === 0 &&
    sessionEntries(entries, "row-column", sessionId).length === 0
  ) {
    return null;
  }
  return (
    <span className="mt-0.5 flex items-center gap-1.5">
      <span className="flex min-w-0 flex-wrap items-center gap-1.5">
        <PluginRowBadges sessionId={sessionId} />
      </span>
      <PluginRowColumn sessionId={sessionId} />
    </span>
  );
}

export function PluginCards() {
  const entries = globalEntries(usePluginUiEntries(), "card");
  if (entries.length === 0) return null;
  return (
    <div
      className="mt-4 w-full max-w-2xl grid grid-cols-1 sm:grid-cols-2 lg:grid-cols-3 gap-3"
      data-testid="plugin-cards"
    >
      {entries.map((e) => {
        const body = payloadStr(e, "body");
        return (
          <div key={entryKey(e)} className={`${TONED_CARD} ${toneClasses(entryTone(e))}`} data-plugin-id={e.plugin_id}>
            <div className="font-semibold text-sm">{payloadStr(e, "title")}</div>
            {body && <div className="mt-1 text-meta text-text-secondary whitespace-pre-wrap">{body}</div>}
          </div>
        );
      })}
    </div>
  );
}

const HOME_PANE_TITLE = "border-b border-surface-700/40 px-4 py-2.5 font-semibold text-sm text-text-primary";

/** Host-wide panes on the overview, sharing the session pane renderer. */
export function PluginHomePanes() {
  const entries = globalEntries(usePluginUiEntries(), "home-pane");
  if (entries.length === 0) return null;
  return (
    <div className="mt-4 flex w-full max-w-2xl flex-col gap-3" data-testid="plugin-home-panes">
      {entries.map((e) => {
        const title = payloadStr(e, "title");
        const safe = safeHref(payloadStr(e, "href"));
        return (
          <div key={entryKey(e)} className={`${CARD} !px-0 overflow-hidden`} data-plugin-id={e.plugin_id}>
            {title && safe && (
              <a
                {...pluginLinkProps(safe)}
                className={`${HOME_PANE_TITLE} flex items-center gap-2 hover:bg-surface-700/40 focus-visible:!-outline-offset-2`}
              >
                <span className="min-w-0 wrap-anywhere">{title}</span>
                <ArrowUpRight className="size-3.5 shrink-0 text-text-dim" aria-hidden />
              </a>
            )}
            {title && !safe && <div className={HOME_PANE_TITLE}>{title}</div>}
            <PluginPaneBody entry={e} titleInChrome />
          </div>
        );
      })}
    </div>
  );
}

export function PluginDetailBadges({ sessionId }: { sessionId: string }) {
  const entries = byOrder(sessionEntries(usePluginUiEntries(), "detail-badge", sessionId));
  if (entries.length === 0) return null;
  return (
    <div className="flex flex-wrap items-center gap-1.5" data-testid="plugin-detail-badges">
      {entries.map((e) => (
        <EntryBadge key={entryKey(e)} entry={e} />
      ))}
    </div>
  );
}

export function PluginComposerStatus({ sessionId }: { sessionId: string }) {
  const entries = byOrder(sessionEntries(usePluginUiEntries(), "composer-status", sessionId));
  if (entries.length === 0) return null;
  return (
    <div
      className="flex max-h-14 min-w-0 flex-wrap items-center gap-1.5 overflow-y-auto"
      data-testid="plugin-composer-status"
    >
      {entries.map((e) => (
        <EntryBadge key={entryKey(e)} entry={e} />
      ))}
    </div>
  );
}

export function PluginComposerActions({
  sessionId,
  getSnapshot,
}: {
  sessionId: string;
  getSnapshot: () => ComposerActionSnapshot;
}) {
  return sessionEntries(usePluginUiEntries(), "composer-action", sessionId).map((entry) => (
    <ComposerActionButton key={entryKey(entry)} entry={entry} sessionId={sessionId} getSnapshot={getSnapshot} />
  ));
}

/** The phone + sheet's plugin group: the same composer actions as full-width sheet rows. */
export function PluginComposerActionRows({
  sessionId,
  getSnapshot,
}: {
  sessionId: string;
  getSnapshot: () => ComposerActionSnapshot;
}) {
  const entries = sessionEntries(usePluginUiEntries(), "composer-action", sessionId).filter(
    (e) => payloadStr(e, "label") && payloadStr(e, "method"),
  );
  if (entries.length === 0) return null;
  return (
    <div className="mt-2 border-t border-surface-700/50 px-1 pt-2">
      <div className={`pb-1 ${MENU_HEADING_TEXT}`}>From plugins</div>
      <div role="group" aria-label="From plugins" className="flex flex-col gap-1">
        {entries.map((entry) => (
          <ComposerActionButton
            key={entryKey(entry)}
            entry={entry}
            sessionId={sessionId}
            getSnapshot={getSnapshot}
            sheet
          />
        ))}
      </div>
    </div>
  );
}

function ComposerActionButton({
  entry,
  sessionId,
  getSnapshot,
  sheet = false,
}: {
  entry: PluginUiEntry;
  sessionId: string;
  getSnapshot: () => ComposerActionSnapshot;
  sheet?: boolean;
}) {
  const label = payloadStr(entry, "label");
  const method = payloadStr(entry, "method");
  const [posting, setPosting] = useState(false);
  const postingRef = useRef(false);
  const poke = usePluginUiPoke();
  if (!label || !method) return null;
  const disabled = entry.payload.disabled === true;
  const onClick = async () => {
    if (postingRef.current || disabled) return;
    postingRef.current = true;
    setPosting(true);
    try {
      const { text, selectionStart, selectionEnd } = getSnapshot();
      const accepted = await invokePluginAction(entry.plugin_id, method, sessionId, {
        composer: { text, selection_start: selectionStart, selection_end: selectionEnd },
      });
      if (accepted) poke();
    } finally {
      postingRef.current = false;
      setPosting(false);
    }
  };
  return (
    <button
      type="button"
      onClick={onClick}
      disabled={disabled || posting}
      title={payloadStr(entry, "tooltip") || label}
      aria-label={label}
      aria-busy={posting || undefined}
      data-testid="plugin-composer-action"
      className={
        sheet
          ? `${MENU_OPTION_ROW} rounded-lg font-medium text-text-primary`
          : `inline-flex h-8 items-center justify-center gap-1 rounded-md border border-surface-700 bg-surface-800 px-2.5 text-[12px] md:text-meta ${toneClasses(entryTone(entry))} hover:bg-surface-700 disabled:cursor-not-allowed disabled:opacity-60 transition-colors duration-100`
      }
    >
      {posting ? (
        <Spinner className={`${sheet ? "mt-0.5 " : ""}size-3.5 shrink-0`} />
      ) : (
        renderIcon(lucideIcon(payloadStr(entry, "icon")), `size-3.5 shrink-0${sheet ? " mt-0.5" : ""}`)
      )}
      <span className={sheet ? "min-w-0 flex-1" : "max-w-24 truncate"}>{label}</span>
    </button>
  );
}
