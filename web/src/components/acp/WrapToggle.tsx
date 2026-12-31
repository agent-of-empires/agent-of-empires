/* eslint-disable react-refresh/only-export-components */
// Per-block line-wrap toggle for tool output and code blocks. Blocks start from `acp.wrap_tool_output`.

import { useCallback, useState, type ReactNode } from "react";
import { WrapText } from "lucide-react";

import { useAcpPrefs } from "../../lib/acpPrefs";
import { CopyMarkdownButton } from "./CopyMarkdownButton";

/** `initial` overrides the setting for blocks that should start one way, such as prose-like text. */
export function useWrapState(initial?: boolean): [boolean, () => void] {
  const { wrapToolOutput } = useAcpPrefs();
  // Null until the user flips this block, so an untouched block follows the setting.
  const [override, setOverride] = useState<boolean | null>(null);
  const wrapped = override ?? initial ?? wrapToolOutput;
  const toggle = useCallback(() => setOverride(!wrapped), [wrapped]);
  return [wrapped, toggle];
}

/** A 44px touch target that still draws, and sizes its row, at 32px: the extra height is an invisible overhang
 *  below it, since a card clips anything above its top edge. Only for a button nothing tappable sits under.
 *  It stacks above the block's text, whose wrapped lines are positioned and would otherwise take the tap. */
const TOUCH_TARGET =
  "relative z-[1] pointer-coarse:min-w-11 pointer-coarse:after:absolute pointer-coarse:after:inset-x-0 pointer-coarse:after:top-0 pointer-coarse:after:-bottom-3";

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
        `inline-flex min-h-8 items-center gap-1 rounded px-2 text-[10px] md:text-meta uppercase tracking-wider ${TOUCH_TARGET}`,
        wrapped ? "bg-brand-700/10 text-brand-400" : "text-text-dim hover:bg-surface-800 hover:text-text-secondary",
      ].join(" ")}
    >
      <WrapText className="h-3 w-3" />
      Wrap
    </button>
  );
}

/** Slim in-flow strip for blocks without a header of their own. `copyText` adds a copy of the whole block;
 *  `label` makes it the block's header row. */
export function WrapBar({
  wrapped,
  onToggle,
  copyText,
  label,
  copyLabel = "Copy output",
}: {
  wrapped: boolean;
  onToggle: () => void;
  copyText?: string;
  label?: ReactNode;
  copyLabel?: string;
}) {
  return (
    <div className={`flex items-center px-1 ${label === undefined ? "justify-end" : "justify-between"}`}>
      {label !== undefined && (
        <span className="min-w-0 px-2 font-mono text-meta text-text-dim [overflow-wrap:anywhere]">{label}</span>
      )}
      <span className="flex shrink-0 items-center">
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
