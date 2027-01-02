import { useRef, useState } from "react";
import { ChevronRight } from "lucide-react";
import type { CostWindow, SystemHealth, UsageCost } from "../lib/api";
import { useSystemHealth } from "../hooks/useSystemHealth";
import { useSidebarCompact } from "../lib/sidebarCompact";
import { safeGetItem, safeSetItem } from "../lib/safeStorage";
import { useOutsideDismiss } from "./useOutsideDismiss";
import {
  COST_WINDOWS,
  COST_WINDOW_STORAGE_KEY,
  formatBytes,
  formatPercent,
  parseCostWindow,
  useSystemHealthEnabled,
} from "../lib/systemHealth";

/** Band colors mirror the TUI strip: calm reads as running green, warn as the
 *  waiting amber, critical as the error red. */
const STATUS_COLOR: Record<SystemHealth["status"], string> = {
  ok: "text-status-running",
  warn: "text-status-warning-text",
  critical: "text-status-error",
};

/** Format an amount with the currency's symbol, matching the TUI; an
 *  unknown currency keeps its name so units are never mixed. */
function formatCost(cost: UsageCost | undefined): string {
  if (!cost) return "?";
  const symbol = { USD: "$", EUR: "€", GBP: "£", JPY: "¥" }[cost.currency.toUpperCase()];
  return symbol ? `${symbol}${cost.amount.toFixed(2)}` : `${cost.amount.toFixed(2)} ${cost.currency}`;
}

/** Each currency stays separate; never compare amounts in unlike units. */
function formatAgentCost(cost: UsageCost | undefined, costs: UsageCost[] | undefined): string {
  if (costs?.length) return costs.map((entry) => formatCost(entry)).join(", ");
  return formatCost(cost);
}

/** Each currency stays separate; no currency is invented when none was reported. */
function formatCostTotals(costs: UsageCost[] | undefined): string {
  if (!costs?.length) return "?";
  return costs.map((entry) => formatCost(entry)).join(", ");
}

function storedCostWindow(): CostWindow {
  return parseCostWindow(safeGetItem(COST_WINDOW_STORAGE_KEY));
}

function DetailRow({ label, value }: { label: string; value: string }) {
  return (
    <div className="flex gap-2">
      <span className="w-14 shrink-0 text-text-secondary">{label}</span>
      <span className="tabular-nums">{value}</span>
    </div>
  );
}

/** The sidebar footer strip, gated on the same "System health strip"
 *  setting as the TUI's. Renders and polls nothing while the setting is off. */
export function SidebarSystemHealth() {
  const enabled = useSystemHealthEnabled();
  // The compact rail is 88px wide, which the readout cannot fit without
  // wrapping, so the strip stands down there rather than shipping a second
  // cramped layout of the same numbers.
  const compact = useSidebarCompact();
  // The disclosure state sets the poll rate, so it lives with the poll rather
  // than inside the strip: only an open drill-down needs a fast refresh.
  const [expanded, setExpanded] = useState(false);
  const [costWindow, setCostWindow] = useState<CostWindow>(storedCostWindow);
  const health = useSystemHealth(enabled && !compact, expanded, costWindow);
  const changeCostWindow = (next: CostWindow) => {
    setCostWindow(next);
    safeSetItem(COST_WINDOW_STORAGE_KEY, next);
  };
  if (!enabled || compact) return null;
  return (
    <SystemHealthStrip
      health={health}
      expanded={expanded}
      onToggle={() => setExpanded((v) => !v)}
      costWindow={costWindow}
      onCostWindowChange={changeCostWindow}
    />
  );
}

/** Compact host-health readout on a line of its own above the sidebar's footer controls, with the per-agent table
 *  opening above it. Mirrors the TUI's strip and its drill-down. */
export function SystemHealthStrip({
  health,
  expanded,
  onToggle,
  costWindow,
  onCostWindowChange,
}: {
  health: SystemHealth | null;
  expanded: boolean;
  onToggle: () => void;
  costWindow: CostWindow;
  onCostWindowChange: (window: CostWindow) => void;
}) {
  const ref = useRef<HTMLDivElement>(null);
  // The drill-down floats over the list, so a click elsewhere or Escape closes it.
  useOutsideDismiss(expanded, [ref], () => onToggle());
  if (!health) return null;

  const memoryKnown = health.memory_total_bytes > 0;
  const memory = memoryKnown ? formatPercent(health.memory_used_bytes / health.memory_total_bytes) : "?";
  const bandColor = STATUS_COLOR[health.status];
  const aggregateCost = formatCostTotals(health.cost_totals);
  const costLabel = health.cost_window ?? costWindow;
  const load = health.load_average ? health.load_average.map((v) => v.toFixed(2)).join(" / ") : "? / ? / ?";
  const swap =
    health.swap_total_bytes > 0
      ? `${formatBytes(health.swap_used_bytes)} / ${formatBytes(health.swap_total_bytes)}`
      : "none";

  return (
    <div
      ref={ref}
      className="order-first basis-full min-w-0 text-[11px] md:text-meta"
      data-testid="system-health-strip"
    >
      <button
        onClick={() => onToggle()}
        aria-expanded={expanded}
        title="System health"
        className="w-full min-h-8 flex items-center gap-1.5 px-2 rounded-md hover:bg-surface-800/50 cursor-pointer transition-colors min-w-0"
      >
        {/* Large text at the narrowest width puts Mem on a second line rather than past the edge. */}
        <span className="flex min-w-0 flex-wrap gap-x-2 text-left whitespace-nowrap font-medium tabular-nums">
          {/* As wide as three digits, so Mem stays in place as the figure changes. */}
          <span className="min-w-[5.1em]">CPU {formatPercent(health.cpu_fraction)}</span>
          <span className={bandColor}>Mem {memory}</span>
          <span className="text-text-secondary">
            Cost {aggregateCost}/{costLabel}
          </span>
        </span>
        {/* Left out whole where it doesn't fit, like the TUI's: it then wraps past the empty item to a clipped line. */}
        <span className="flex h-[1lh] min-w-0 flex-1 flex-wrap justify-end overflow-hidden text-text-secondary tabular-nums">
          <span className="h-full" />
          <span className="whitespace-nowrap">
            {health.agent_count} agents · {health.proc_count} procs
          </span>
        </span>
        <ChevronRight
          size={12}
          className={`shrink-0 text-text-secondary transition-transform ${expanded ? "rotate-90" : ""}`}
        />
      </button>

      {expanded && (
        <div
          className="absolute bottom-full left-2 right-2 z-20 mb-1 p-2 space-y-2 rounded-lg border border-surface-700/60 bg-surface-850 shadow-xl"
          data-testid="system-health-detail"
        >
          <div className="space-y-0.5">
            <div className="flex gap-2">
              <span className="w-14 shrink-0 text-text-secondary">Status</span>
              {/* The server names the band; upper-casing it here keeps the
                  status row reading like the TUI's without a second table. */}
              <span className={`font-medium ${bandColor}`}>{health.status.toUpperCase()}</span>
            </div>
            <DetailRow
              label="Memory"
              value={
                memoryKnown
                  ? `${memory}   ${formatBytes(health.memory_used_bytes)} / ${formatBytes(health.memory_total_bytes)}`
                  : "?"
              }
            />
            <div className="flex items-center gap-2">
              <span className="w-14 shrink-0 text-text-secondary">Cost</span>
              <span className="tabular-nums">
                {aggregateCost} ({costLabel})
              </span>
              <div className="ml-auto flex gap-1" role="group" aria-label="Cost time window">
                {COST_WINDOWS.map((entry) => (
                  <button
                    key={entry}
                    type="button"
                    aria-pressed={costWindow === entry}
                    onClick={() => onCostWindowChange(entry)}
                    className={`px-1.5 py-0.5 rounded text-[11px] cursor-pointer ${
                      costWindow === entry
                        ? "bg-surface-700 text-text-primary font-medium"
                        : "text-text-secondary hover:bg-surface-800/60"
                    }`}
                  >
                    {entry}
                  </button>
                ))}
              </div>
            </div>
            <DetailRow label="Load" value={load} />
            <DetailRow label="Swap" value={swap} />
          </div>

          {health.agents.length === 0 ? (
            <div className="text-text-secondary">No running AoE agents</div>
          ) : (
            <table className="w-full tabular-nums">
              <thead className="text-text-secondary">
                <tr>
                  <th className="text-left font-medium">Agent</th>
                  {/* "Mem", not "RSS": a sandboxed row reports the container's
                      memory usage, which is not a resident-set sum. */}
                  <th className="text-right font-medium">CPU</th>
                  <th className="text-right font-medium">Mem</th>
                  <th className="text-right font-medium">Procs</th>
                  <th className="text-right font-medium">Cost</th>
                </tr>
              </thead>
              <tbody>
                {health.agents.map((agent) => (
                  <tr key={agent.id}>
                    <td className="truncate max-w-0 w-full pr-2">
                      {agent.title}
                      {agent.sandboxed && <span className="text-text-secondary"> [container]</span>}
                    </td>
                    <td className="text-right">{formatPercent(agent.cpu_fraction)}</td>
                    <td className="text-right">{agent.memory_bytes == null ? "?" : formatBytes(agent.memory_bytes)}</td>
                    <td className="text-right">{agent.procs ?? "?"}</td>
                    <td className="text-right">{formatAgentCost(agent.usage?.cost, agent.usage?.costs)}</td>
                  </tr>
                ))}
              </tbody>
            </table>
          )}
        </div>
      )}
    </div>
  );
}
