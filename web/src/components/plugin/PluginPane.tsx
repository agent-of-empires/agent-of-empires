import { useEffect, useLayoutEffect, useRef, type FocusEvent } from "react";
import { useLazyPane } from "../../hooks/useLazyPane";
import type { PluginUiEntry } from "../../lib/api";
import { usePluginUiRefreshing } from "../../lib/pluginUiContext";
import { lucideIcon, payloadStr, toneTextClass, validTone } from "../../lib/pluginUi";
import { DetailBlock } from "./paneBlocks";
import { Spinner } from "./SlotChrome";
import { isObject, objectList, renderIcon, str, type Obj } from "./slotPayload";

/** Only these stub keys carry into a rendered pane; any other stub key could suppress the rendered content form. */
function stubPresentation(payload: Obj): Obj {
  return Object.fromEntries(
    ["title", "icon", "default_location"].filter((key) => payload[key] !== undefined).map((key) => [key, payload[key]]),
  );
}

/** What the control is called and does, or null when another control in the pane is the same: a reload could swap the two. */
function soleIdentity(body: Element, el: Element): string | null {
  const identity = (control: Element) =>
    JSON.stringify([
      control.getAttribute("aria-label") ?? control.textContent,
      control.getAttribute("data-pane-action") ?? control.getAttribute("href"),
    ]);
  const same = [...body.querySelectorAll(el.tagName)].filter((other) => identity(other) === identity(el));
  return same.length === 1 ? identity(el) : null;
}

/** A reload removes the focused control with the old content. The content it loads gives focus back to the same
 *  control, or nothing does: focus arriving later would put a button under keys meant for the page. */
function useFocusAcrossReload(pane: string, loading: boolean) {
  const bodyRef = useRef<HTMLDivElement>(null);
  const held = useRef<{ pane: string; el: Element; identity: string | null; reloading?: boolean } | null>(null);
  useLayoutEffect(() => {
    const was = held.current;
    const body = bodyRef.current;
    if (!was || !body) return;
    if (was.pane === pane && was.el.isConnected) {
      was.identity = soleIdentity(body, was.el);
      return;
    }
    const waiting = was.pane === pane && was.identity !== null && document.activeElement === document.body;
    if (waiting && loading) {
      was.reloading = true;
      return;
    }
    held.current = null;
    if (!waiting || !was.reloading) return;
    const controls = [...body.querySelectorAll<HTMLElement>(was.el.tagName)];
    controls.find((el) => soleIdentity(body, el) === was.identity)?.focus();
  });
  // A click on text leaves focus on the page, so no focus event tells that the user moved on.
  useEffect(() => {
    const onPointerDown = () => {
      if (held.current && !held.current.el.isConnected) held.current = null;
    };
    document.addEventListener("pointerdown", onPointerDown, true);
    return () => document.removeEventListener("pointerdown", onPointerDown, true);
  }, []);
  const onFocus = (e: FocusEvent) => {
    held.current = { pane, el: e.target, identity: soleIdentity(e.currentTarget, e.target) };
  };
  // Removal can blur too, and so can leaving the window, which keeps the active element.
  const onBlur = ({ target }: FocusEvent) =>
    queueMicrotask(() => {
      if (target.isConnected && document.activeElement !== target && held.current?.el === target) held.current = null;
    });
  return { ref: bodyRef, onFocus, onBlur };
}

/** The scrollable body of one plugin pane: a `blocks` list or the simple
 *  `{ title, body }` form, plus an optional pinned footer. */
export function PluginPaneBody({
  entry: stub,
  titleInChrome = false,
}: {
  entry: PluginUiEntry;
  /** The caller already renders the payload title. */
  titleInChrome?: boolean;
}) {
  const lazy = useLazyPane(stub);
  const entry =
    lazy?.status === "ready" ? { ...stub, payload: { ...stubPresentation(stub.payload), ...lazy.payload } } : stub;
  const blocks = objectList(entry.payload, "blocks");
  const title = titleInChrome ? undefined : payloadStr(entry, "title");
  const body = payloadStr(entry, "body");
  const footer = isObject(entry.payload.footer) ? entry.payload.footer : undefined;
  const refreshing = usePluginUiRefreshing();
  const focus = useFocusAcrossReload(`${stub.plugin_id}/${stub.id}/${stub.session_id}`, lazy?.status === "loading");
  return (
    <div
      className="relative flex flex-1 min-h-0 flex-col"
      data-testid="plugin-pane-body"
      data-plugin-id={entry.plugin_id}
    >
      {/* Outside the scroller, inside its p-3 top gutter: no layout shift, never covers content at scroll-top. */}
      {refreshing && (
        <div
          role="status"
          aria-label="Refreshing"
          className="pointer-events-none absolute right-3 top-0 z-10 text-text-dim"
          data-testid="plugin-pane-refreshing"
        >
          <Spinner className="size-3" />
        </div>
      )}
      <div className="min-h-0 flex-1 overflow-auto p-3" {...focus}>
        {lazy?.status === "failed" ? (
          <div className="text-meta text-text-secondary" data-testid="plugin-pane-failed">
            Could not load this pane.
          </div>
        ) : blocks ? (
          <div className="flex flex-col gap-1.5">
            {blocks.map((b, i) => (
              <DetailBlock key={i} block={b} pluginId={entry.plugin_id} sessionId={entry.session_id} />
            ))}
          </div>
        ) : (
          <>
            {title && <div className="font-semibold text-sm text-text-primary">{title}</div>}
            {body && (
              <div className="mt-1 text-[13px] md:text-body leading-normal text-text-secondary whitespace-pre-wrap">
                {body}
              </div>
            )}
          </>
        )}
      </div>
      {footer && <PaneFooter footer={footer} />}
    </div>
  );
}

function PaneFooter({ footer }: { footer: Obj }) {
  const text = str(footer, "text");
  const value = str(footer, "value");
  if (!text && !value) return null;
  return (
    <div
      className="flex shrink-0 items-center gap-1.5 border-t border-surface-700/50 px-3 py-1.5 text-meta text-text-secondary"
      data-testid="plugin-pane-footer"
    >
      {renderIcon(lucideIcon(str(footer, "icon")), "size-3 shrink-0")}
      {text && <span className="min-w-0 truncate">{text}</span>}
      {value && <span className={`ml-auto shrink-0 ${toneTextClass(validTone(footer.tone))}`}>{value}</span>}
    </div>
  );
}
