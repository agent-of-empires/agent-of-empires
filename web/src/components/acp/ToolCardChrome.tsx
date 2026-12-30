/* eslint-disable react-refresh/only-export-components */
// Shared header, body blocks, and helpers for the per-kind tool cards.

import {
  useCallback,
  useEffect,
  useMemo,
  useRef,
  useState,
  useSyncExternalStore,
  type CSSProperties,
  type SetStateAction,
} from "react";
import { ArrowUpRight, ChevronDown } from "lucide-react";

import { useShikiTheme } from "../../hooks/useShikiTheme";
import { parseJsonObject } from "../../lib/acpArgs";
import { useAcpPrefs } from "../../lib/acpPrefs";
import type { ActivityRow, ToolCall, ToolOutputBlock } from "../../lib/acpTypes";
import { hasAnsi, parseAnsi, type AnsiSegment, type AnsiStyle } from "../../lib/ansi";
import { highlightSnippet, peekHighlight } from "../../lib/snippetHighlighter";
import { useAcpFileRef } from "./AcpFileRefContext";
import { useToolExpansionStore, useToolId, type ExpansionOverride } from "./ToolExpansion";
import { useToolDisplayMode } from "./ToolDisplayMode";
import { CopyMarkdownButton } from "./CopyMarkdownButton";
import { WrapBar, WrapLines, WrapToggle, useWrapState } from "./WrapToggle";

/** The daemon's sentence for a reply the agent did not share. */
export function WithheldReply({ result }: { result?: ActivityRow }) {
  if (!result?.outputRedacted) return null;
  return <p className="px-3 pb-1 text-meta italic text-text-secondary">{result.text}</p>;
}

export interface ToolCardProps {
  tool: ToolCall;
  result?: ActivityRow;
}

export type Status = "running" | "ok" | "err" | "stopped";

export function statusFor(result?: ActivityRow): Status {
  if (!result) return "running";
  if (result.kind === "tool_error") return "err";
  if (result.kind === "tool_stopped") return "stopped";
  return "ok";
}

/** Keep partial native output readable without creating a terminal tool result. */
export function toolOutput(tool: ToolCall, result?: ActivityRow): ToolOutputBlock[] | undefined {
  if (result) return result.output;
  const output = parseJsonObject(tool.args_preview)?._aoe_partial_output;
  return Array.isArray(output) ? (output as ToolOutputBlock[]) : undefined;
}

/** Keys AcpRuntime smuggles through `args_preview`; never shown as user input. */
export function isAcpBookkeepingKey(key: string): boolean {
  return (
    key === "_aoe_title" ||
    key === "_aoe_started_at" ||
    key === "_aoe_parent_tool_call_id" ||
    key === "_aoe_tool_name" ||
    key === "_aoe_raw_tool_name" ||
    key === "_aoe_diffs" ||
    key === "_aoe_tool_presentation" ||
    key === "_aoe_question" ||
    key === "_aoe_partial_output"
  );
}

export function useToolArgs(tool: ToolCall) {
  return useMemo(() => parseJsonObject(tool.args_preview), [tool.args_preview]);
}

/** Earliest start to latest completion across a run of calls; open-ended while any runs. */
export function spanTimes(items: { tool: ToolCall; result?: ActivityRow }[]) {
  const startedAt = items
    .map((i) => i.tool.started_at)
    .sort()
    .at(0);
  const endedAt = items.every((i) => i.result)
    ? items
        .map((i) => i.result!.at)
        .sort()
        .at(-1)
    : undefined;
  return { startedAt, endedAt };
}

/** Expand state. Failed cards open by default and compact density closes the
 *  rest; a user toggle overrides the baseline only for the density it was made in.
 *  Inside a `ToolIdProvider` the toggle lives in the shared store, so it outlives
 *  a remount. `seed` starts a local card at that state in the current density, as a
 *  group that absorbs its children's open state. */
export function useToolCardExpansion(status: Status, defaultOpen = false, seed?: boolean) {
  const density = useToolDisplayMode();
  const baseline = status === "err" ? true : density === "compact" ? false : defaultOpen;
  const store = useToolExpansionStore();
  const id = useToolId();
  const shared = store !== null && id !== null;
  const [local, setLocal] = useState<ExpansionOverride | null>(() =>
    seed === undefined ? null : { density, open: seed },
  );
  const stored = useSyncExternalStore(
    store?.subscribe ?? noopSubscribe,
    () => (shared ? store.get(id) : null),
    () => null,
  );
  const override = shared ? stored : local;
  const active = override && override.density === density ? override.open : null;
  const open = active ?? baseline;
  const setOpen = useCallback(
    (action: SetStateAction<boolean>) => {
      const next = (prev: ExpansionOverride | null): ExpansionOverride => {
        const current = prev && prev.density === density ? prev.open : baseline;
        return { density, open: typeof action === "function" ? action(current) : action };
      };
      if (shared) store.update(id, next);
      else setLocal(next);
    },
    [density, baseline, shared, store, id],
  );
  return [open, setOpen] as const;
}

const noopSubscribe = () => () => {};

function StatusDot({ status, neutral }: { status: Status; neutral?: boolean }) {
  const cls =
    status === "running"
      ? "bg-brand-400 animate-pulse"
      : neutral || status === "stopped"
        ? "bg-text-dim/60"
        : status === "ok"
          ? "bg-status-running"
          : "bg-status-error";
  return <span className={`h-2 w-2 shrink-0 rounded-full ${cls}`} />;
}

function StatusBadge({ status }: { status: Status }) {
  if (status === "running") {
    return (
      <span className="inline-flex items-center gap-1 text-[11px] md:text-meta text-text-dim">
        <span className="h-1.5 w-1.5 rounded-full bg-brand-400 animate-pulse" />
        running
      </span>
    );
  }
  if (status === "err") {
    return <span className="text-[11px] md:text-meta text-status-error">failed</span>;
  }
  return <span className="text-[11px] md:text-meta text-text-dim">{status === "stopped" ? "stopped" : "done"}</span>;
}

interface CardChromeProps {
  status: Status;
  icon: React.ReactNode;
  label: string;
  primary: React.ReactNode;
  meta?: React.ReactNode;
  expanded: boolean;
  onToggle?: () => void;
  body?: React.ReactNode;
  /** Always rendered below the header, regardless of `expanded`. */
  subBody?: React.ReactNode;
  /** Once settled, show a neutral dot and no badge: a child failure does not fail the group. */
  neutralOnDone?: boolean;
  /** Header click navigates elsewhere, so show an arrow instead of a chevron. */
  navigate?: boolean;
  /** Durations count from the adapter's tool_call frame, which can precede the
   *  real subprocess start, so they run long. */
  startedAt?: string;
  endedAt?: string;
}

export function CardChrome({
  status,
  icon,
  label,
  primary,
  meta,
  expanded,
  onToggle,
  body,
  subBody,
  startedAt,
  endedAt,
  neutralOnDone,
  navigate,
}: CardChromeProps) {
  const { showToolDurations } = useAcpPrefs();
  const Header = onToggle ? "button" : "div";
  const showNeutral = neutralOnDone === true && status !== "running";
  const toolId = useToolId();
  return (
    <div
      data-tool-id={toolId ?? undefined}
      className="my-1 overflow-hidden rounded-md border border-surface-700 bg-surface-800/50 text-sm"
    >
      <Header
        type={onToggle ? "button" : undefined}
        onClick={onToggle}
        className={[
          "flex w-full items-center gap-2 px-3 py-1.5 text-left",
          onToggle ? "cursor-pointer hover:bg-surface-800" : "",
        ].join(" ")}
      >
        <StatusDot status={status} neutral={showNeutral} />
        <span className="text-text-dim">{icon}</span>
        <span
          title={label}
          className="max-w-1/2 shrink-0 truncate text-[11px] md:text-meta uppercase tracking-wider text-text-dim"
        >
          {label}
        </span>
        <span className="min-w-0 flex-1 truncate font-mono text-xs md:text-meta text-text-secondary">{primary}</span>
        {meta}
        {showToolDurations && startedAt && <DurationLabel startedAt={startedAt} endedAt={endedAt} />}
        {!showNeutral && <StatusBadge status={status} />}
        {onToggle && navigate && <ArrowUpRight className="h-3.5 w-3.5 text-text-dim" />}
        {onToggle && !navigate && (
          <ChevronDown
            className={["h-3.5 w-3.5 text-text-dim transition-transform", expanded ? "rotate-180" : ""].join(" ")}
          />
        )}
      </Header>
      {subBody}
      {expanded && body}
    </div>
  );
}

function DurationLabel({ startedAt, endedAt }: { startedAt: string; endedAt?: string }) {
  const running = !endedAt;
  const [now, setNow] = useState(() => Date.now());
  useEffect(() => {
    if (!running) return;
    const id = setInterval(() => setNow(Date.now()), 1000);
    return () => clearInterval(id);
  }, [running]);
  const start = Date.parse(startedAt);
  if (!Number.isFinite(start)) return null;
  const end = endedAt ? Date.parse(endedAt) : now;
  if (!Number.isFinite(end)) return null;
  const text = formatDurationMs(Math.max(0, end - start));
  const caveat =
    "counts from the agent's first tool_call frame, which can fire before the subprocess actually starts (upstream limitation)";
  return (
    <span
      className="text-[11px] md:text-meta text-text-dim tabular-nums"
      title={running ? `running ${text}; ${caveat}` : `${text}; ${caveat}`}
    >
      {text}
    </span>
  );
}

export function formatDurationMs(ms: number): string {
  if (ms < 1000) return `${ms} ms`;
  if (ms < 60_000) return `${(ms / 1000).toFixed(1)}s`;
  const totalSec = Math.floor(ms / 1000);
  return `${Math.floor(totalSec / 60)}m ${totalSec % 60}s`;
}

/** `45s`, `3m 14s`, `1h 7m`, `2d 4h`, dropping a zero remainder. */
export function formatDurationSeconds(seconds: number): string {
  const s = Math.max(0, Math.floor(seconds));
  const pair = (whole: number, unit: string, rem: number, remUnit: string) =>
    rem === 0 ? `${whole}${unit}` : `${whole}${unit} ${rem}${remUnit}`;
  if (s < 60) return `${s}s`;
  const m = Math.floor(s / 60);
  if (m < 60) return pair(m, "m", s % 60, "s");
  const h = Math.floor(m / 60);
  if (h < 24) return pair(h, "h", m % 60, "m");
  return pair(Math.floor(h / 24), "d", h % 24, "h");
}

/** Labelled, copyable raw text block ("input" / "output"). */
export function RawBlock({ label, text }: { label: "input" | "output"; text: string }) {
  const [wrapped, toggleWrap] = useWrapState();
  return (
    <div className="border-t border-surface-800 bg-surface-950 px-3 py-2">
      <div className="mb-1 flex items-center justify-between text-[10px] md:text-meta uppercase tracking-wider text-text-dim">
        <span>{label}</span>
        <span className="flex items-center">
          <WrapToggle wrapped={wrapped} onToggle={toggleWrap} />
          <CopyMarkdownButton compact source={text} label={`Copy ${label}`} />
        </span>
      </div>
      <pre
        className={`font-mono text-[11px] md:text-meta ${label === "input" ? "text-text-muted" : "text-text-secondary"} ${wrapped ? "wrap-lines" : "overflow-x-auto whitespace-pre"}`}
      >
        {wrapped ? <WrapLines text={text} /> : text}
      </pre>
    </div>
  );
}

export function PlaceholderLine({ children }: { children: React.ReactNode }) {
  return (
    <div className="border-t border-surface-800 bg-surface-950 px-3 py-2 text-meta text-text-secondary italic">
      {children}
    </div>
  );
}

// Tool output is agent-controlled: never let a `javascript:` uri reach a sink.
// Media `src` only takes schemes the browser loads over http.
export const SAFE_LINK_SCHEMES = new Set(["http:", "https:", "file:", "mailto:"]);
export const SAFE_MEDIA_SCHEMES = new Set(["http:", "https:"]);

export function safeUri(uri: string, schemes: ReadonlySet<string>): string | null {
  try {
    return schemes.has(new URL(uri, window.location.href).protocol) ? uri : null;
  } catch {
    return null;
  }
}

/** Strip a single outer markdown fence, returning its language hint. */
export function unwrapMarkdownFence(text: string): { text: string; lang: string | null } {
  const m = text.match(/^```([\w+-]+)?\s*\n([\s\S]*?)\n```\s*$/);
  if (!m) return { text, lang: null };
  return { text: m[2] ?? "", lang: m[1] ?? null };
}

const HIGHLIGHT_MAX = 20_000;

export function HighlightedBlock({
  text,
  language,
  maxLines = 20,
  unwrapFence = true,
  label,
  bare = false,
  copyLabel,
  copy = true,
  onShowAll,
  wrap,
}: {
  text: string;
  language?: string;
  maxLines?: number;
  /** Adapters fence their output; a file's own fences are content. */
  unwrapFence?: boolean;
  /** Title on the wrap bar, which then serves as the block's header. */
  label?: React.ReactNode;
  copyLabel?: string;
  /** False where the surrounding header already copies the same text. */
  copy?: boolean;
  /** Called when the reader asks for the hidden lines, so a surrounding fold can open too. */
  onShowAll?: () => void;
  /** Starts wrapped or not regardless of the wrap setting; the reader can still flip it. */
  wrap?: boolean;
  /** Inside a block that draws its own divider and background. */
  bare?: boolean;
}) {
  // Keyed by the inputs that produced it, so a superseded request resolving
  // before its effect cleanup renders nothing. Theme is left out of the key so
  // a theme switch keeps the old palette until the re-highlight lands.
  // NUL-delimited (as the escape sequence: a raw NUL byte in source makes git
  // treat the file as binary) so field concatenations cannot collide.
  const [showAll, setShowAll] = useState(false);
  const [wrapped, toggleWrap] = useWrapState(wrap);
  const rootRef = useRef<HTMLDivElement>(null);
  const shiki = useShikiTheme();
  const unwrapped = unwrapFence ? unwrapMarkdownFence(text) : { text, lang: null };
  const effectiveLang = unwrapped.lang ?? language;
  const lines = unwrapped.text.split("\n");
  const limit = showAll ? 1_000_000 : maxLines;
  const shown = lines.length <= limit ? unwrapped.text : lines.slice(0, limit).join("\n");
  const truncated = Math.max(0, lines.length - limit);
  // Shiki cannot highlight SGR escapes, so ANSI output renders styled spans instead.
  const ansi = hasAnsi(shown);
  // Highlighting runs on the main thread: a huge text, such as one long command line, stays plain.
  const highlightLang = shown.length <= HIGHLIGHT_MAX ? effectiveLang : undefined;
  const inputKey = `${highlightLang ?? ""}\u0000${shown}`;
  // A cache hit renders highlighted on first paint, so a remounted block never flashes plain text.
  const cached = useMemo(
    () =>
      !ansi && highlightLang
        ? peekHighlight(shown, { langHint: highlightLang, theme: shiki.theme, appearance: shiki.appearance })
        : undefined,
    [ansi, highlightLang, shown, shiki.theme, shiki.appearance],
  );
  // Kept in sync with cache hits so a later theme switch shows the latest rendered palette.
  const [result, setResult] = useState<{ key: string; html: string } | null>(() =>
    cached !== undefined ? { key: inputKey, html: cached } : null,
  );
  if (cached !== undefined && (result?.key !== inputKey || result.html !== cached)) {
    setResult({ key: inputKey, html: cached });
  }

  useEffect(() => {
    if (ansi) return;
    let cancelled = false;
    if (!highlightLang) return;
    if (cached !== undefined) return;
    (async () => {
      try {
        const out = await highlightSnippet(shown, {
          langHint: highlightLang,
          theme: shiki.theme,
          appearance: shiki.appearance,
        });
        if (cancelled || !out) return;
        setResult({ key: inputKey, html: out });
      } catch {
        // Unknown language: stay plain.
      }
    })();
    return () => {
      cancelled = true;
    };
  }, [highlightLang, shown, inputKey, shiki.theme, shiki.appearance, ansi, cached]);

  const html = cached ?? (result && result.key === inputKey ? result.html : null);
  // A titled bar already spaces the text from the top, like the other titled cards.
  const pad = label === undefined ? "px-3 py-2" : "px-3 pb-2";

  return (
    <div
      ref={rootRef}
      tabIndex={-1}
      className={bare ? "outline-none" : "border-t border-surface-800 bg-surface-950 outline-none"}
    >
      <WrapBar
        wrapped={wrapped}
        onToggle={toggleWrap}
        copyText={copy ? unwrapped.text : undefined}
        label={label}
        copyLabel={copyLabel}
      />
      {ansi ? (
        <AnsiBlock text={shown} wrapped={wrapped} pad={pad} />
      ) : html ? (
        <div
          className={`${pad} text-xs md:text-meta [&_pre]:!bg-transparent [&_pre]:!m-0 [&_pre]:!p-0 ${wrapped ? "wrap-lines" : "overflow-x-auto"}`}
          dangerouslySetInnerHTML={{ __html: html }}
        />
      ) : (
        <pre
          className={`${pad} text-xs md:text-meta font-mono text-text-secondary ${wrapped ? "wrap-lines" : "overflow-x-auto whitespace-pre"}`}
        >
          {wrapped ? <WrapLines text={shown} /> : shown}
        </pre>
      )}
      {truncated > 0 && (
        <button
          type="button"
          onClick={(e) => {
            // The button goes away once every line shows; keep focus in the block instead of dropping it on the page.
            if (document.activeElement === e.currentTarget) rootRef.current?.focus({ preventScroll: true });
            setShowAll(true);
            onShowAll?.();
          }}
          className="block w-full border-t border-surface-800 px-3 py-1 text-center text-meta text-text-secondary hover:bg-surface-800 pointer-coarse:min-h-11"
        >
          Show {truncated} more line{truncated === 1 ? "" : "s"}
        </button>
      )}
    </div>
  );
}

/** Splits styled segments at newlines so each source line can be its own element. */
export function splitAnsiLines(segments: AnsiSegment[]): AnsiSegment[][] {
  const lines: AnsiSegment[][] = [[]];
  for (const seg of segments) {
    seg.text.split("\n").forEach((part, i) => {
      if (i > 0) lines.push([]);
      if (part) lines[lines.length - 1]!.push({ ...seg, text: part });
    });
  }
  return lines;
}

/** Terminal output is column-sensitive, so it scrolls unless the block is wrapped. */
function AnsiBlock({ text, wrapped, pad }: { text: string; wrapped: boolean; pad: string }) {
  const segments = useMemo(() => parseAnsi(text), [text]);
  const lines = useMemo(() => (wrapped ? splitAnsiLines(segments) : null), [wrapped, segments]);
  const renderSegments = (segs: AnsiSegment[]) =>
    segs.map((seg, i) => {
      const href = seg.url ? safeUri(seg.url, SAFE_LINK_SCHEMES) : null;
      return href ? (
        <a
          key={i}
          href={href}
          target="_blank"
          rel="noopener noreferrer"
          style={ansiSegmentStyle(seg.style)}
          className="underline"
        >
          {seg.text}
        </a>
      ) : (
        <span key={i} style={ansiSegmentStyle(seg.style)}>
          {seg.text}
        </span>
      );
    });
  return (
    <pre
      className={`${pad} text-xs md:text-meta font-mono text-text-primary ${wrapped ? "wrap-lines" : "overflow-x-auto whitespace-pre"}`}
    >
      {lines
        ? lines.map((segs, i) => (
            <span key={i} className="wrap-line">
              {renderSegments(segs)}
            </span>
          ))
        : renderSegments(segments)}
    </pre>
  );
}

function ansiSegmentStyle(style: AnsiStyle): CSSProperties {
  const fg = style.inverse ? style.bg : style.fg;
  const bg = style.inverse ? style.fg : style.bg;
  return {
    color: fg,
    backgroundColor: bg,
    fontWeight: style.bold ? 600 : undefined,
    fontStyle: style.italic ? "italic" : undefined,
    textDecoration: style.underline ? "underline" : undefined,
    opacity: style.dim ? 0.65 : undefined,
  };
}

/** Header file path; opens the in-app viewer when a handler exists, without toggling the card. */
export function ClickableFilePath({ rawPath, display }: { rawPath: string; display: React.ReactNode }) {
  const { onOpenFileRef } = useAcpFileRef();
  if (!onOpenFileRef || rawPath === "(unknown file)") {
    return <span title={rawPath}>{display}</span>;
  }
  return (
    <button
      type="button"
      title={rawPath}
      onClick={(e) => {
        e.stopPropagation();
        onOpenFileRef({ path: rawPath });
      }}
      className="cursor-pointer text-left hover:text-text-primary hover:underline"
    >
      {display}
    </button>
  );
}
