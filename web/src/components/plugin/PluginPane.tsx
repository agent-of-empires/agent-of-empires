import { Component, createRef, type ReactNode } from "react";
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

/** When an update removes the focused control, the scroller takes the focus in the same step: the keyboard keeps its
 *  place, and no button gets the focus later, under a key meant for something else. */
class PaneScroller extends Component<{ children: ReactNode }> {
  private readonly scroller = createRef<HTMLDivElement>();

  getSnapshotBeforeUpdate(): boolean {
    return !!this.scroller.current?.contains(document.activeElement);
  }

  componentDidUpdate(_props: unknown, _state: unknown, hadFocus: boolean) {
    const scroller = this.scroller.current;
    if (!hadFocus || !scroller || document.activeElement !== document.body) return;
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
        {this.props.children}
      </div>
    );
  }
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
      <PaneScroller>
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
