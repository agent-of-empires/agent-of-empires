// A tool call's input and output, rendered by what they hold, with the exact
// text one click away.

import {
  createContext,
  useCallback,
  useContext,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  type ComponentPropsWithoutRef,
  type ReactNode,
} from "react";
import ReactMarkdown from "react-markdown";
import remarkBreaks from "remark-breaks";
import remarkGfm from "remark-gfm";

import {
  objectView,
  outputView,
  parseExact,
  type PayloadItem,
  type PayloadValue,
  type PayloadView,
  type SectionKind,
  type ValueNode,
} from "../../lib/toolPayload";
import { CopyMarkdownButton } from "./CopyMarkdownButton";
import { HighlightedBlock, RawBlock, SAFE_LINK_SCHEMES, isAcpBookkeepingKey, safeUri } from "./ToolCardChrome";

const REMARK_PLUGINS = [remarkGfm, remarkBreaks];

// Tool output is agent-controlled: a link must pass the scheme allowlist.
function SafeLink({ href, children }: ComponentPropsWithoutRef<"a">) {
  const safe = href ? safeUri(href, SAFE_LINK_SCHEMES) : null;
  return safe ? (
    <a href={safe} target="_blank" rel="noopener noreferrer">
      {children}
    </a>
  ) : (
    <>{children}</>
  );
}

// Never load a URL from tool output: an image is shown as its alt text.
function InertImage({ alt, src }: ComponentPropsWithoutRef<"img">) {
  const label = alt || (typeof src === "string" ? src : "");
  return label ? <span className="text-text-dim">[image: {label}]</span> : null;
}

// The shared table styles keep cells on one line; this wrapper is what scrolls a wide table.
function ScrollTable({ children }: ComponentPropsWithoutRef<"table">) {
  return (
    <div className="acp-table-block">
      <div className="acp-table-wrap">
        <table>{children}</table>
      </div>
    </div>
  );
}

export const MARKDOWN_COMPONENTS = { a: SafeLink, img: InertImage, table: ScrollTable };

/** The size HighlightedBlock uses, so tables, prose and code in one card read alike. */
const BODY_TEXT = "text-xs md:text-meta";

/** Same row as the wrap bar of a code block, so every block's header lines up. */
function BlockHeader({ label, children }: { label: string; children?: ReactNode }) {
  return (
    <div className="flex items-center justify-between px-1">
      <span className="min-w-0 px-2 font-mono text-meta text-text-dim [overflow-wrap:anywhere]">{label}</span>
      <span className="flex min-h-8 shrink-0 items-center">{children}</span>
    </div>
  );
}

/** Opens the enclosing folds, so showing all of an inner block never leaves an outer one clipping it. */
const FoldContext = createContext<(() => void) | null>(null);

/** Shiki's `<pre>` is a Tab stop, and so is a block that scrolls. */
const TAB_STOPS = "a, button, pre, .overflow-x-auto, .acp-table-wrap";

/** Takes what a closed fold cuts off out of the Tab order. Folds nest, so any one around counts. */
function updateTabOrder(body: HTMLElement) {
  for (const stop of body.querySelectorAll<HTMLElement>(TAB_STOPS)) {
    const { top, bottom } = stop.getBoundingClientRect();
    const table = stop.parentElement!.closest(".acp-table-wrap")?.getBoundingClientRect();
    const hiddenBy = (fold: Element) => {
      const cut = fold.getBoundingClientRect().bottom;
      // Focusing a row scrolled out above can land it below the cut, unless the whole table shows.
      return top >= cut || (table !== undefined && bottom <= table.top && table.bottom > cut);
    };
    let fold = stop.closest("[data-folded]");
    while (fold && !hiddenBy(fold)) fold = fold.parentElement!.closest("[data-folded]");
    if (fold) {
      stop.dataset.tabindex ??= stop.getAttribute("tabindex") ?? "";
      stop.tabIndex = -1;
    } else if (stop.dataset.tabindex !== undefined) {
      if (stop.dataset.tabindex) stop.setAttribute("tabindex", stop.dataset.tabindex);
      else stop.removeAttribute("tabindex");
      delete stop.dataset.tabindex;
    }
  }
}

// Folds by line count, or by rendered height once laid out, so one long wrapped line folds too.
function Fold({ rows, maxRows, children }: { rows: number; maxRows: number; children: ReactNode }) {
  const [showAll, setShowAll] = useState(false);
  const [tall, setTall] = useState(false);
  const expandOuter = useContext(FoldContext);
  const expand = useCallback(() => {
    setShowAll(true);
    expandOuter?.();
  }, [expandOuter]);
  const bodyRef = useRef<HTMLDivElement | null>(null);
  const maxHeight = `${maxRows * 1.6}em`;
  const measure = useCallback(
    (el: HTMLDivElement | null) => {
      bodyRef.current = el;
      if (!el || showAll || typeof ResizeObserver === "undefined") return;
      const limit = Number.parseFloat(getComputedStyle(el).fontSize) * maxRows * 1.6;
      const content = el.firstElementChild;
      if (!content) return;
      const observer = new ResizeObserver(() => {
        setTall(content.scrollHeight > limit);
        updateTabOrder(el);
      });
      observer.observe(content);
      // An update or late highlighting can move or swap a Tab stop at the same height.
      const changes = new MutationObserver(() => updateTabOrder(el));
      changes.observe(content, { childList: true, characterData: true, subtree: true });
      return () => {
        observer.disconnect();
        changes.disconnect();
      };
    },
    [maxRows, showAll],
  );
  const folds = !showAll && (tall || rows > maxRows);
  useLayoutEffect(() => updateTabOrder(bodyRef.current!), [folds]);
  return (
    <>
      <div
        ref={measure}
        tabIndex={-1}
        data-folded={folds || undefined}
        // A table scrolls inside a fold.
        onScrollCapture={folds ? (e) => updateTabOrder(e.currentTarget) : undefined}
        className={folds ? "overflow-hidden outline-none" : "outline-none"}
        style={folds ? { maxHeight } : undefined}
      >
        <FoldContext.Provider value={expand}>{children}</FoldContext.Provider>
      </div>
      {folds && (
        <button
          type="button"
          onClick={(e) => {
            // The button goes away with the fold; keep focus in the payload instead of dropping it on the page.
            if (document.activeElement === e.currentTarget) bodyRef.current?.focus({ preventScroll: true });
            expand();
          }}
          className="block w-full border-t border-surface-800 px-3 py-1 text-center text-meta text-text-secondary hover:bg-surface-800 pointer-coarse:min-h-11"
        >
          Show all
        </button>
      )}
    </>
  );
}

function rowCount(node: ValueNode): number {
  switch (node.t) {
    case "text":
      return node.s.split("\n").length;
    case "json":
      return node.s.split("\n").length;
    case "list":
      return node.inline
        ? 1
        : Math.max(
            1,
            node.items.reduce((n, i) => n + rowCount(i), 0),
          );
    case "more":
      return 1;
  }
}

/** A field's React key: its name, so fold state follows it when others come and go. The "N more" entry gets
 *  one no field name can take, since a real value is never a `more` node. */
const entryKey = (key: string, value?: ValueNode) => (value?.t === "more" ? "\u0000more" : `=${key}`);

// A narrow table stacks each key over its value; a wide one caps the key column.
function KeyValues({ entries }: { entries: PayloadValue[] }) {
  return (
    <div className="@container min-w-0">
      <dl
        data-testid="key-values"
        className="grid grid-cols-1 gap-x-3 gap-y-0.5 @sm:grid-cols-[fit-content(40%)_minmax(0,1fr)] [&>div:last-child>dd]:mb-0"
      >
        {entries.map((e) => (
          <div key={entryKey(e.key, e.value)} className="contents">
            <dt className="min-w-0 font-mono text-text-dim [overflow-wrap:anywhere]">{e.label}</dt>
            <dd className="mb-1 min-w-0 pl-2 @sm:mb-0 @sm:pl-0">
              <ValueTree node={e.value} />
            </dd>
          </div>
        ))}
      </dl>
    </div>
  );
}

const EMPTY = "font-mono text-text-dim";

function ValueTree({ node }: { node: ValueNode }) {
  switch (node.t) {
    case "text":
      if (node.s === "") return <span className={EMPTY}>""</span>;
      return node.long ? (
        <pre className="whitespace-pre-wrap break-words font-mono text-text-secondary">{node.s}</pre>
      ) : (
        <span className="whitespace-pre-wrap break-words font-mono text-text-secondary">{node.s}</span>
      );
    case "json":
      if (node.s === "{}") return <span className={EMPTY}>{"{}"}</span>;
      return <pre className="whitespace-pre-wrap break-words font-mono text-text-secondary">{node.s}</pre>;
    case "list":
      if (node.items.length === 0) return <span className={EMPTY}>[]</span>;
      if (node.inline) {
        return (
          <span className="flex flex-wrap gap-1">
            {node.items.map((item, i) => (
              <span
                key={i}
                className="min-w-0 max-w-full whitespace-pre-wrap rounded bg-surface-800 px-1.5 font-mono text-text-secondary [overflow-wrap:anywhere]"
                data-testid="value-pill"
              >
                {item.t === "text" ? item.s : null}
              </span>
            ))}
          </span>
        );
      }
      return (
        <ol className="space-y-1">
          {node.items.map((item, i) => (
            <li key={i} className="border-l-2 border-surface-700 pl-2">
              <ValueTree node={item} />
            </li>
          ))}
        </ol>
      );
    case "more":
      return (
        <span className="italic text-text-dim" data-testid="value-more">
          {node.n} more, see Raw
        </span>
      );
  }
}

function MarkdownBody({ text, maxRows }: { text: string; maxRows: number }) {
  // A streaming transcript re-renders every card per chunk; parse only when this text changes.
  const rendered = useMemo(
    () => (
      <ReactMarkdown remarkPlugins={REMARK_PLUGINS} components={MARKDOWN_COMPONENTS}>
        {text}
      </ReactMarkdown>
    ),
    [text],
  );
  return (
    <Fold rows={text.split("\n").length} maxRows={maxRows}>
      <div
        data-testid="tool-markdown"
        className={`acp-markdown px-3 pb-2 leading-relaxed text-text-secondary [overflow-wrap:anywhere] ${BODY_TEXT}`}
      >
        {rendered}
      </div>
    </Fold>
  );
}

/** One titled long text: its header row carries the title and wrap/copy where they apply.
 *  `whole` marks a section holding a tool's entire text output: the block's header already copies it, and only
 *  there is an outer fence the adapter's wrapping rather than content. A field's plain text reads like a
 *  paragraph, so it starts wrapped; code, diffs and whole outputs follow the wrap setting. */
function Section({
  label,
  kind,
  text,
  language,
  maxRows,
  name,
  whole,
}: {
  label: string;
  kind: SectionKind;
  text: string;
  language?: string;
  maxRows: number;
  name: string;
  whole: boolean;
}) {
  const expandFolds = useContext(FoldContext);
  if (kind === "markdown") {
    return (
      <>
        <BlockHeader label={label}>
          {!whole && <CopyMarkdownButton compact source={text} label={`Copy ${name}`} />}
        </BlockHeader>
        <MarkdownBody text={text} maxRows={maxRows} />
      </>
    );
  }
  const lang = kind === "diff" ? "diff" : kind === "code" ? language : undefined;
  return (
    <HighlightedBlock
      onShowAll={expandFolds ?? undefined}
      bare
      label={label}
      text={text}
      language={lang}
      maxLines={maxRows}
      unwrapFence={whole && kind === "text"}
      wrap={kind === "text" && !whole ? true : undefined}
      copy={!whole}
      copyLabel={`Copy ${name}`}
    />
  );
}

function RawToggle({ raw, onToggle }: { raw: boolean; onToggle: () => void }) {
  return (
    <button
      type="button"
      aria-pressed={raw}
      title={raw ? "Show formatted" : "Show the exact text"}
      onClick={(e) => {
        e.stopPropagation();
        onToggle();
      }}
      className={[
        "inline-flex min-h-8 items-center justify-center rounded px-2 text-[10px] md:text-meta uppercase tracking-wider pointer-coarse:min-h-11 pointer-coarse:min-w-11",
        raw ? "bg-brand-700/10 text-brand-400" : "text-text-dim hover:bg-surface-800 hover:text-text-secondary",
      ].join(" ")}
    >
      Raw
    </button>
  );
}

// flow-root keeps the last card's bottom margin inside the block's background.
const BLOCK = "flow-root border-t border-surface-800 bg-surface-950";
const CARD = "mx-3 mb-2 overflow-hidden rounded-lg border border-surface-800 bg-surface-900/40";
// A fieldset draws its name into the top border; min-w-0 undoes its min-content width so it shrinks like a card.
const GROUP = "mx-3 mb-2 min-w-0 rounded-lg border border-surface-800 bg-surface-900/40";

const fieldRows = (entries: PayloadValue[]) => entries.reduce((n, e) => n + rowCount(e.value), 0);

/** Rows an item's card takes once folded on its own, title row included. */
function itemRows(item: PayloadItem, maxRows: number): number {
  switch (item.kind) {
    case "group":
      return 1 + Math.min(cardRows({ items: item.items }, maxRows), maxRows * 3);
    case "fields":
      return Math.min(fieldRows(item.entries), maxRows);
    default:
      return 1 + Math.min(item.text.split("\n").length, maxRows);
  }
}

function cardRows(view: PayloadView, maxRows: number): number {
  const items = view.items.reduce((n, i) => n + itemRows(i, maxRows), 0);
  return items + (view.list ? Math.min(rowCount(view.list), maxRows) : 0);
}

/** One card per item; a long run of them folds as a whole. A group's card holds its own run, laid out the same. */
function Cards({ view, maxRows, whole }: { view: PayloadView; maxRows: number; whole: boolean }) {
  return (
    <Fold rows={cardRows(view, maxRows)} maxRows={maxRows * 3}>
      <div className="flow-root">
        {view.list && (
          <div data-testid="payload-fields" className={CARD}>
            <Fold rows={rowCount(view.list)} maxRows={maxRows}>
              <div className={`px-3 py-2 ${BODY_TEXT}`}>
                <ValueTree node={view.list} />
              </div>
            </Fold>
          </div>
        )}
        {view.items.map((item) => (
          <Card
            key={entryKey(item.key, item.kind === "fields" ? item.entries[0]?.value : undefined)}
            item={item}
            maxRows={maxRows}
            whole={whole}
          />
        ))}
      </div>
    </Fold>
  );
}

function FieldsTable({ entries, maxRows, className }: { entries: PayloadValue[]; maxRows: number; className: string }) {
  return (
    <Fold rows={fieldRows(entries)} maxRows={maxRows}>
      <div className={`${className} ${BODY_TEXT}`}>
        <KeyValues entries={entries} />
      </div>
    </Fold>
  );
}

function Card({ item, maxRows, whole }: { item: PayloadItem; maxRows: number; whole: boolean }) {
  switch (item.kind) {
    case "fields":
      return (
        <div data-testid="payload-fields" className={CARD}>
          <FieldsTable entries={item.entries} maxRows={maxRows} className="px-3 py-2" />
        </div>
      );
    case "group": {
      // An object of plain values is its own table; one with nested parts holds a run of cards.
      const only = item.items.length === 1 && item.items[0]!.kind === "fields" ? item.items[0] : null;
      return (
        <fieldset data-testid="payload-group" className={GROUP}>
          <legend className="ml-2 max-w-[calc(100%-1rem)] px-1 font-mono text-meta text-text-dim [overflow-wrap:anywhere]">
            {item.label}
          </legend>
          {only ? (
            <div data-testid="payload-fields">
              <FieldsTable entries={only.entries} maxRows={maxRows} className="px-3 pb-2" />
            </div>
          ) : (
            <div className="pt-1">
              <Cards view={{ items: item.items }} maxRows={maxRows} whole={false} />
            </div>
          )}
        </fieldset>
      );
    }
    default:
      return (
        <div data-testid="payload-section" className={CARD}>
          {/* The section caps its own line count; this fold only catches wrapped lines that run too tall. */}
          <Fold rows={0} maxRows={maxRows + 4}>
            <Section
              label={item.label}
              name={item.key}
              whole={whole}
              kind={item.kind}
              text={item.text}
              language={item.language}
              maxRows={maxRows}
            />
          </Fold>
        </div>
      );
  }
}

/** Input and output share this: a header row, then the payload's cards. Raw swaps the cards for the exact text. */
function PayloadBlock({
  testId,
  label,
  view,
  exact,
  exactLanguage,
  maxRows,
}: {
  testId: string;
  label: string;
  view: PayloadView;
  exact: string;
  exactLanguage?: string;
  maxRows: number;
}) {
  const [raw, setRaw] = useState(false);
  // Text that is not JSON is shown as one section holding all of it, which the header already copies.
  const whole = exactLanguage !== "json";
  return (
    <div data-testid={testId} className={BLOCK}>
      <BlockHeader label={label}>
        <RawToggle raw={raw} onToggle={() => setRaw((v) => !v)} />
        <CopyMarkdownButton compact source={exact} label={`Copy ${label}`} />
      </BlockHeader>
      {raw ? (
        <div className={CARD}>
          <HighlightedBlock
            bare
            label={exactLanguage ?? "text"}
            text={exact}
            language={exactLanguage}
            maxLines={maxRows}
            unwrapFence={false}
            copy={false}
          />
        </div>
      ) : (
        <Cards view={view} maxRows={maxRows} whole={whole} />
      )}
    </div>
  );
}

/** A tool's arguments, laid out as cards. */
export function ToolInputBlock({ rawText, omit }: { rawText: string; omit?: readonly string[] }) {
  const parsed = useMemo(() => {
    const hide = (k: string) => isAcpBookkeepingKey(k) || Boolean(omit?.includes(k));
    let args: unknown;
    try {
      args = parseExact(rawText);
    } catch {
      return null;
    }
    if (args === null || typeof args !== "object" || Array.isArray(args)) return null;
    const entries = Object.entries(args);
    const shown = Object.fromEntries(entries.filter(([k]) => !hide(k)));
    // The recorded text as is, unless aoe's own keys have to come out of it.
    const exact = entries.some(([k]) => hide(k)) ? JSON.stringify(shown, null, 2) : rawText;
    return { view: objectView(shown, hide), exact };
  }, [rawText, omit]);
  if (!parsed) return <RawBlock label="input" text={rawText} />;
  const { view, exact } = parsed;
  if (view.items.length === 0) return null;
  return <PayloadBlock testId="tool-input" label="input" view={view} exact={exact} exactLanguage="json" maxRows={16} />;
}

/** A tool's result: a JSON object laid out like the input, any other text as one card. */
export function ToolOutputBlock({
  text,
  maxLines = 24,
  prose = false,
}: {
  text: string;
  maxLines?: number;
  prose?: boolean;
}) {
  const view = useMemo(() => outputView(text, prose), [text, prose]);
  return (
    <PayloadBlock
      testId="tool-output"
      label="output"
      view={view}
      exact={text}
      exactLanguage={view.json ? "json" : undefined}
      maxRows={maxLines}
    />
  );
}
