// A tool call's input and output, rendered by what they hold, with the exact
// text one click away.

import {
  useCallback,
  useMemo,
  useRef,
  useState,
  type ComponentPropsWithoutRef,
  type ReactNode,
  type RefCallback,
} from "react";
import ReactMarkdown from "react-markdown";
import remarkBreaks from "remark-breaks";
import remarkGfm from "remark-gfm";

import { inputView, outputView, parseExact, type SectionKind, type ValueNode } from "../../lib/toolPayload";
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

const MARKDOWN_COMPONENTS = { a: SafeLink, img: InertImage, table: ScrollTable };

/** The size HighlightedBlock uses, so tables, prose and code in one card read alike. */
const BODY_TEXT = "text-xs md:text-meta";

/** Same row as the wrap bar of a code block, so every block's header lines up. */
function BlockHeader({ label, children }: { label: string; children?: ReactNode }) {
  return (
    <div className="flex items-center justify-between px-1">
      <span className="min-w-0 truncate px-2 font-mono text-meta text-text-dim">{label}</span>
      <span className="flex min-h-8 items-center">{children}</span>
    </div>
  );
}

// Folds by line count, or by rendered height once laid out, so one long wrapped line folds too.
function Fold({ rows, maxRows, children }: { rows: number; maxRows: number; children: ReactNode }) {
  const [showAll, setShowAll] = useState(false);
  const [tall, setTall] = useState(false);
  const maxHeight = `${maxRows * 1.6}em`;
  const measure = useCallback(
    (el: HTMLDivElement | null) => {
      if (!el || showAll || typeof ResizeObserver === "undefined") return;
      const limit = Number.parseFloat(getComputedStyle(el).fontSize) * maxRows * 1.6;
      const content = el.firstElementChild;
      if (!content) return;
      const observer = new ResizeObserver(() => setTall(content.scrollHeight > limit));
      observer.observe(content);
      return () => observer.disconnect();
    },
    [maxRows, showAll],
  );
  const folds = !showAll && (tall || rows > maxRows);
  return (
    <>
      <div ref={measure} className={folds ? "overflow-hidden" : undefined} style={folds ? { maxHeight } : undefined}>
        {children}
      </div>
      {folds && (
        <button
          type="button"
          onClick={() => setShowAll(true)}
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
    case "map":
      return Math.max(
        1,
        node.entries.reduce((n, e) => n + rowCount(e.value), 0),
      );
    case "more":
      return 1;
  }
}

// Each level measures its own width: a narrow one stacks key over value, a wide one caps the key column.
function KeyValues({ entries }: { entries: { key: string; value: ValueNode }[] }) {
  return (
    <div className="@container min-w-0">
      <dl
        data-testid="key-values"
        className="grid grid-cols-1 gap-x-3 gap-y-0.5 @sm:grid-cols-[fit-content(40%)_minmax(0,1fr)]"
      >
        {entries.map((e) => (
          <div key={e.key} className="contents">
            <dt className="min-w-0 font-mono text-text-dim [overflow-wrap:anywhere]">{e.key}</dt>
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
      return <pre className="whitespace-pre-wrap break-words font-mono text-text-secondary">{node.s}</pre>;
    case "list":
      if (node.items.length === 0) return <span className={EMPTY}>[]</span>;
      if (node.inline) {
        return (
          <span className="flex flex-wrap gap-1">
            {node.items.map((item, i) => (
              <span
                key={i}
                className="whitespace-pre-wrap rounded bg-surface-800 px-1.5 font-mono text-text-secondary"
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
    case "map":
      if (node.entries.length === 0) return <span className={EMPTY}>{"{}"}</span>;
      return <KeyValues entries={node.entries} />;
    case "more":
      return (
        <span className="italic text-text-dim" data-testid="value-more">
          {node.n} more, see Raw
        </span>
      );
  }
}

function TreeBody({ node, maxRows }: { node: ValueNode; maxRows: number }) {
  return (
    <Fold rows={rowCount(node)} maxRows={maxRows}>
      <div data-testid="tool-tree" className={`px-3 pb-2 ${BODY_TEXT}`}>
        <ValueTree node={node} />
      </div>
    </Fold>
  );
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

/** One titled block: its header row carries the title, `extra` controls, and wrap/copy where they apply. */
function Section({
  label,
  kind,
  text,
  language,
  maxRows,
  extra,
}: {
  label: string;
  kind: SectionKind;
  text: string;
  language?: string;
  maxRows: number;
  extra?: ReactNode;
}) {
  if (kind === "markdown") {
    return (
      <>
        <BlockHeader label={label}>
          {extra}
          <CopyMarkdownButton compact source={text} label={`Copy ${label}`} />
        </BlockHeader>
        <MarkdownBody text={text} maxRows={maxRows} />
      </>
    );
  }
  const lang = kind === "diff" ? "diff" : kind === "code" ? language : undefined;
  return (
    <HighlightedBlock
      bare
      label={label}
      extra={extra}
      text={text}
      language={lang}
      maxLines={maxRows}
      unwrapFence={kind === "text"}
      copyLabel={`Copy ${label}`}
    />
  );
}

/** The toggle sits in a different header in each mode, so the new one takes focus back if the old one had it. */
function useRawMode() {
  const [raw, setRaw] = useState(false);
  const refocusRef = useRef(false);
  const buttonRef = useCallback((el: HTMLButtonElement | null) => {
    if (!el || !refocusRef.current) return;
    refocusRef.current = false;
    el.focus();
  }, []);
  const toggle = (
    <RawToggle
      raw={raw}
      buttonRef={buttonRef}
      onToggle={(hadFocus) => {
        refocusRef.current = hadFocus;
        setRaw((v) => !v);
      }}
    />
  );
  return [raw, toggle] as const;
}

function RawToggle({
  raw,
  buttonRef,
  onToggle,
}: {
  raw: boolean;
  buttonRef: RefCallback<HTMLButtonElement>;
  onToggle: (hadFocus: boolean) => void;
}) {
  return (
    <button
      ref={buttonRef}
      type="button"
      aria-pressed={raw}
      title={raw ? "Show formatted" : "Show the exact text"}
      onClick={(e) => {
        e.stopPropagation();
        onToggle(document.activeElement === e.currentTarget);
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

const BLOCK = "border-t border-surface-800 bg-surface-950";
const DIVIDED = "border-t border-surface-800";

/** Arguments as a key/value tree plus one section per long text. */
export function ToolInputBlock({ rawText, omit }: { rawText: string; omit?: string }) {
  const [raw, toggle] = useRawMode();
  const parsed = useMemo(() => {
    const hide = (k: string) => isAcpBookkeepingKey(k) || k === omit;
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
    return { view: inputView(shown, hide), exact };
  }, [rawText, omit]);
  if (!parsed) return <RawBlock label="input" text={rawText} />;
  const { view, exact } = parsed;
  if (view.fields.length === 0 && view.sections.length === 0) return null;
  if (raw) {
    return (
      <div data-testid="tool-input" className={BLOCK}>
        <HighlightedBlock
          bare
          label="input"
          extra={toggle}
          text={exact}
          language="json"
          maxLines={40}
          unwrapFence={false}
          copyLabel="Copy input"
        />
      </div>
    );
  }
  return (
    <div data-testid="tool-input" className={BLOCK}>
      <BlockHeader label="input">
        {toggle}
        <CopyMarkdownButton compact source={exact} label="Copy input" />
      </BlockHeader>
      {view.fields.length > 0 && (
        <div className={`px-3 pb-2 ${BODY_TEXT}`}>
          <KeyValues entries={view.fields} />
        </div>
      )}
      {view.sections.map((s) => (
        <div key={s.key} data-testid="tool-input-section" className={DIVIDED}>
          <Section label={s.key} kind={s.kind} text={s.text} language={s.language} maxRows={16} />
        </div>
      ))}
    </div>
  );
}

/** Output as a tree for JSON, a coloured diff, plain text, or markdown for a tool that writes prose. */
export function ToolOutputBlock({
  text,
  maxLines = 24,
  prose = false,
}: {
  text: string;
  maxLines?: number;
  prose?: boolean;
}) {
  const [raw, toggle] = useRawMode();
  const view = useMemo(() => outputView(text, prose), [text, prose]);
  return (
    <div data-testid="tool-output" className={BLOCK}>
      {raw ? (
        <HighlightedBlock bare label="output" extra={toggle} text={text} maxLines={maxLines} unwrapFence={false} />
      ) : view.kind === "tree" ? (
        <>
          <BlockHeader label="output">
            {toggle}
            <CopyMarkdownButton compact source={text} label="Copy output" />
          </BlockHeader>
          <TreeBody node={view.node} maxRows={maxLines} />
        </>
      ) : (
        <Section label="output" kind={view.kind} text={view.text} maxRows={maxLines} extra={toggle} />
      )}
    </div>
  );
}
