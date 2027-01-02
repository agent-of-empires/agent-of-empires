import { Component, createRef, Fragment, useState, type ReactNode } from "react";
import { useLazyPane } from "../../hooks/useLazyPane";
import type { PluginUiEntry } from "../../lib/api";
import { usePluginUiEntries, usePluginUiRefreshing } from "../../lib/pluginUiContext";
import { PLUGIN_PANE_PREFIX } from "../../lib/pluginPanes";
import { lucideIcon, payloadStr, toneTextClass, validTone } from "../../lib/pluginUi";
import { DetailBlock } from "./paneBlocks";
import { Spinner } from "./SlotChrome";
import {
  isObject,
  keyedBlocks,
  objectList,
  PanePressesContext,
  renderIcon,
  str,
  type Obj,
  type PanePresses,
} from "./slotPayload";

/** Only these stub keys carry into a rendered pane; any other stub key could suppress the rendered content form. */
function stubPresentation(payload: Obj): Obj {
  return Object.fromEntries(
    ["title", "icon", "default_location"].filter((key) => payload[key] !== undefined).map((key) => [key, payload[key]]),
  );
}

interface ScrollerProps {
  /** The pane and session shown. A change replaces the content, so no control carries over. */
  scope: string;
  children: ReactNode;
}

/** Whether the middle of a control shows in every box around it: a section, the pane or the page around it can scroll. */
function isInView(control: Element): boolean {
  const { top, bottom } = control.getBoundingClientRect();
  const middle = (top + bottom) / 2;
  for (let box = control.parentElement; box; box = box.parentElement) {
    const edge = box.getBoundingClientRect();
    if (middle < edge.top || middle > edge.bottom) return false;
  }
  return true;
}

/** When an update removes the focused control, the focus moves in the same step: to the one control that does the same,
 *  if the update put it elsewhere in view, else to the scroller. The keyboard keeps its place, and no button gets
 *  the focus later, under a key meant for something else. */
class PaneScroller extends Component<ScrollerProps> {
  private readonly scroller = createRef<HTMLDivElement>();

  getSnapshotBeforeUpdate(): Element | null {
    const focused = document.activeElement;
    return this.scroller.current?.contains(focused) ? focused : null;
  }

  componentDidUpdate(prev: ScrollerProps, _state: unknown, focused: HTMLElement | null) {
    const scroller = this.scroller.current;
    if (!focused || !scroller || document.activeElement !== document.body) return;
    const action = prev.scope === this.props.scope && focused.dataset.paneAction;
    if (action) {
      const same = scroller.querySelectorAll<HTMLElement>(`[data-pane-action="${CSS.escape(action)}"]`);
      if (same.length === 1 && isInView(same[0]!)) same[0]!.focus({ preventScroll: true });
    }
    if (document.activeElement !== document.body) return;
    // Only while it holds this focus: a lasting tabindex takes a pane without controls out of the browser's Tab order.
    scroller.tabIndex = -1;
    scroller.focus({ preventScroll: true });
  }

  render() {
    return (
      <div
        ref={this.scroller}
        onBlur={({ currentTarget }) => {
          // The window losing the focus blurs it too, but it stays the active element.
          if (document.activeElement !== currentTarget) currentTarget.removeAttribute("tabindex");
        }}
        className="min-h-0 flex-1 overflow-auto p-3 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-inset focus-visible:ring-brand-500"
      >
        <Fragment key={this.props.scope}>{this.props.children}</Fragment>
      </div>
    );
  }
}

/** Resolve the current payload at the leaf, without subscribing the pane layout to body changes. */
export function SessionPluginPaneBody({ paneId, sessionId }: { paneId: string; sessionId: string | null }) {
  const entries = usePluginUiEntries();
  const entry = sessionId
    ? entries.find(
        (entry) =>
          entry.slot === "pane" &&
          entry.session_id === sessionId &&
          `${PLUGIN_PANE_PREFIX}${entry.plugin_id}:${entry.id}` === paneId,
      )
    : undefined;
  return entry ? <PluginPaneBody entry={entry} /> : null;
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
  const presses = useState<PanePresses>({});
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
      <PaneScroller scope={JSON.stringify([entry.plugin_id, entry.id, entry.session_id])}>
        {lazy?.status === "failed" ? (
          <div className="text-meta text-text-secondary" data-testid="plugin-pane-failed">
            Could not load this pane.
          </div>
        ) : blocks ? (
          <PanePressesContext.Provider value={presses}>
            <div className="flex flex-col gap-1.5">
              {keyedBlocks(blocks).map(([key, b]) => (
                <DetailBlock key={key} block={b} pluginId={entry.plugin_id} sessionId={entry.session_id} />
              ))}
            </div>
          </PanePressesContext.Provider>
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
      </PaneScroller>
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
