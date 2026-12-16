/* eslint-disable react-refresh/only-export-components */
// Per-block line-wrap toggle for tool output and code blocks. Blocks start from `acp.wrap_tool_output`.

import { useCallback, useState, type ReactNode } from "react";
import { WrapText } from "lucide-react";

import { useAcpPrefs } from "../../lib/acpPrefs";
import { CopyMarkdownButton } from "./CopyMarkdownButton";

export function useWrapState(): [boolean, () => void] {
  const { wrapToolOutput } = useAcpPrefs();
  // Null until the user flips this block, so an untouched block follows the setting.
  const [override, setOverride] = useState<boolean | null>(null);
  const wrapped = override ?? wrapToolOutput;
  const toggle = useCallback(() => setOverride(!wrapped), [wrapped]);
  return [wrapped, toggle];
}

export function WrapToggle({ wrapped, onToggle }: { wrapped: boolean; onToggle: () => void }) {
  return (
    <button
      type="button"
      aria-pressed={wrapped}
      title={wrapped ? "Line wrap on; click to scroll instead" : "Wrap long lines"}
      onClick={(e) => {
        e.stopPropagation();
        onToggle();
      }}
      className={[
        "inline-flex min-h-8 items-center gap-1 rounded px-2 text-[10px] md:text-meta uppercase tracking-wider pointer-coarse:min-h-11 pointer-coarse:min-w-11",
        wrapped ? "bg-brand-700/10 text-brand-400" : "text-text-dim hover:bg-surface-800 hover:text-text-secondary",
      ].join(" ")}
    >
      <WrapText className="h-3 w-3" />
      Wrap
    </button>
  );
}

/** Slim in-flow strip for blocks without a header of their own. `copyText` adds a copy of the whole block;
 *  `label` and `extra` make it the block's header row. */
export function WrapBar({
  wrapped,
  onToggle,
  copyText,
  label,
  extra,
  copyLabel = "Copy output",
}: {
  wrapped: boolean;
  onToggle: () => void;
  copyText?: string;
  label?: ReactNode;
  extra?: ReactNode;
  copyLabel?: string;
}) {
  return (
    <div className={`flex items-center px-1 ${label === undefined ? "justify-end" : "justify-between"}`}>
      {label !== undefined && <span className="min-w-0 truncate px-2 font-mono text-meta text-text-dim">{label}</span>}
      <span className="flex items-center">
        {extra}
        <WrapToggle wrapped={wrapped} onToggle={onToggle} />
        {copyText !== undefined && <CopyMarkdownButton compact source={copyText} label={copyLabel} />}
      </span>
    </div>
  );
}

/** One element per source line, so CSS can hang-indent and mark wrapped rows. */
export function WrapLines({ text }: { text: string }) {
  return text.split("\n").map((line, i) => (
    <span key={i} className="wrap-line">
      {line}
    </span>
  ));
}
