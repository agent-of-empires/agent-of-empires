/* eslint-disable react-refresh/only-export-components */
// Cards for tools recognised by name or payload rather than ACP kind: MCP,
// memory, skills, workflows, and Claude's scheduling and harness tools.

import { useMemo } from "react";
import ReactMarkdown from "react-markdown";
import remarkGfm from "remark-gfm";
import {
  Activity,
  Brain,
  Calendar,
  CalendarPlus,
  CalendarX,
  Clock,
  Lightbulb,
  Plug,
  Search,
  Send,
  Sparkles,
  Square,
  Workflow,
  Wrench,
  type LucideIcon,
} from "lucide-react";

import { useSkillIndex } from "../../hooks/useSkillIndex";
import { parseJsonObject, pickStr } from "../../lib/acpArgs";
import type { ToolCall } from "../../lib/acpTypes";
import type { AgentProfile } from "../../lib/agentProfile";
import { diffPair } from "../../lib/diffPair";
import { humanizeServer, humanizeVerb } from "../../lib/mcpClassify";
import { cleanRecalledMemory, parseMemoryFrontmatter, type MemoryHit } from "../../lib/memoryClassify";
import { badgeLabel, badgeTone, resolveSkillSource } from "../../lib/skillProvenance";
import { AOE_MCP_SERVER, aoeSessionIds } from "../../lib/aoeTools";
import { StringDiff } from "../diff/StringDiff";
import { SessionLink } from "../SessionLink";
import { ProvenanceBadge } from "../ProvenanceBadge";
import {
  isActiveAgent,
  useBackgroundAgentsFor,
  useBackgroundTasksContext,
  useOpenBackgroundAgentsPane,
  useWorkflowRun,
  workflowPhases,
  workflowRunning,
} from "./backgroundAgentsContext";
import { GenericToolCard } from "./CoreToolCards";
import {
  CardChrome,
  HighlightedBlock,
  RawBlock,
  isAcpBookkeepingKey,
  statusFor,
  useToolArgs,
  useToolCardExpansion,
  type ToolCardProps,
} from "./ToolCardChrome";
import { ToolErrorBody } from "./ToolErrorBody";
import { ToolInputBlock, ToolOutputBlock } from "./ToolPayload";
import { BUTTON_INLINE } from "../../lib/surfaces";

const ICON = "h-3.5 w-3.5";
const TABULAR_META = "hidden md:inline text-[11px] md:text-meta text-text-dim tabular-nums";

const hasUserArgs = (args: Record<string, unknown> | null) =>
  Boolean(args && Object.keys(args).filter((k) => !isAcpBookkeepingKey(k)).length > 0);

/** MCP and skill cards: header plus the copyable input and highlighted output. */
function ArgsCard({
  tool,
  result,
  icon,
  label,
  primary,
  meta,
  subBody,
  outputMaxLines,
  proseOutput = false,
}: ToolCardProps & {
  icon: React.ReactNode;
  label: string;
  primary: React.ReactNode;
  meta?: React.ReactNode;
  subBody?: React.ReactNode;
  outputMaxLines: number;
  proseOutput?: boolean;
}) {
  const status = statusFor(result);
  const [open, setOpen] = useToolCardExpansion(status);
  const args = useToolArgs(tool);
  const output = result?.text ?? "";
  const hasBody = Boolean((args && Object.keys(args).length > 0) || output);
  return (
    <CardChrome
      status={status}
      startedAt={tool.started_at}
      endedAt={result?.at}
      icon={icon}
      label={label}
      primary={primary}
      meta={meta}
      subBody={subBody}
      expanded={open}
      onToggle={status === "err" || hasBody ? () => setOpen((v) => !v) : undefined}
      body={
        <ToolErrorBody status={status} errorText={result?.text}>
          {hasUserArgs(args) && <ToolInputBlock rawText={tool.args_preview} />}
          {output && status !== "err" && (
            <ToolOutputBlock text={output} maxLines={outputMaxLines} prose={proseOutput} />
          )}
        </ToolErrorBody>
      }
    />
  );
}

export function McpToolCard({ tool, result, server, verb }: ToolCardProps & { server: string; verb: string }) {
  const args = useToolArgs(tool);
  // First non-empty string arg, capped, as a header hint.
  const argPreview = useMemo<string | null>(() => {
    for (const [k, v] of Object.entries(args ?? {})) {
      if (isAcpBookkeepingKey(k)) continue;
      if (typeof v === "string" && v.length > 0) return `${k}: ${v.length > 120 ? `${v.slice(0, 117)}…` : v}`;
    }
    return null;
  }, [args]);
  const sessionIds = useMemo(
    () => (server === AOE_MCP_SERVER ? aoeSessionIds(args, result?.text) : []),
    [server, args, result?.text],
  );
  return (
    <ArgsCard
      tool={tool}
      result={result}
      icon={<Plug className={ICON} />}
      label={`MCP · ${humanizeServer(server)}`}
      primary={
        <>
          {humanizeVerb(verb)}
          {argPreview && <span className="ml-2 text-text-dim">· {argPreview}</span>}
        </>
      }
      subBody={
        sessionIds.length > 0 && (
          <div className="px-3 pb-1.5 text-meta text-text-secondary" data-testid="aoe-tool-session-links">
            {"→ "}
            {sessionIds.map((id, i) => (
              <span key={id}>
                {i > 0 && ", "}
                <SessionLink sessionId={id} />
              </span>
            ))}
          </div>
        )
      }
      outputMaxLines={24}
    />
  );
}

/** Claude's Skill tool arrives as `kind: "other"` with the skill id hidden in args. */
export function classifySkill(
  tool: ToolCall,
  profile: AgentProfile,
): { isSkill: true; name: string } | { isSkill: false } {
  if (tool.kind !== "other") return { isSkill: false };
  const title = tool.name?.trim().toLowerCase() ?? "";
  if (!profile.special_titles.skill_names.includes(title)) return { isSkill: false };
  const name = pickStr(parseJsonObject(tool.args_preview), "skill", "name", "skill_name") ?? "skill";
  return { isSkill: true, name };
}

export function SkillToolCard({ tool, result, skillName }: ToolCardProps & { skillName: string }) {
  // Same index as the composer picker and skills manager, so badges agree everywhere.
  const skillIndex = useSkillIndex();
  const skillSource = useMemo(() => resolveSkillSource(skillIndex, skillName), [skillIndex, skillName]);
  return (
    <ArgsCard
      tool={tool}
      result={result}
      icon={<Sparkles className={ICON} />}
      label="skill"
      primary={skillName}
      meta={skillSource && <ProvenanceBadge label={badgeLabel(skillSource)} tone={badgeTone(skillSource)} />}
      outputMaxLines={16}
      proseOutput
    />
  );
}

/** A `workflow` presentation role marks the tool; otherwise the profile's workflow names match. */
export function classifyWorkflow(tool: ToolCall, profile: AgentProfile): boolean {
  if (tool.kind !== "other") return false;
  const role = tool.tool_presentation?.role;
  if (role) return role === "workflow";
  const args = parseJsonObject(tool.args_preview);
  // A permission start can retitle the call; the wire name survives.
  const title = (
    pickStr(args, "_aoe_raw_tool_name") ??
    tool.raw_name ??
    pickStr(args, "_aoe_title") ??
    tool.name ??
    ""
  ).trim();
  return profile.special_titles.workflow_names.includes(title);
}

/** The advisor tool is a plain `other` call named `advisor`. */
export function classifyAdvisor(tool: ToolCall): boolean {
  if (tool.kind !== "other") return false;
  const args = parseJsonObject(tool.args_preview);
  const name = (
    pickStr(args, "_aoe_raw_tool_name") ??
    tool.raw_name ??
    pickStr(args, "_aoe_title") ??
    tool.name ??
    ""
  ).trim();
  return name === "advisor";
}

/** What the API returns when it withholds the advisor's reply. */
export const ADVISOR_REDACTED_TEXT = "Advisor guidance applied server-side.";

export function AdvisorToolCard({ tool, result }: ToolCardProps) {
  const status = statusFor(result);
  const [open, setOpen] = useToolCardExpansion(status);
  const output = result?.text ?? "";
  const args = useToolArgs(tool);
  const hasInput = args ? hasUserArgs(args) : Boolean(tool.args_preview);
  const hidden = output === ADVISOR_REDACTED_TEXT;
  return (
    <CardChrome
      status={status}
      startedAt={tool.started_at}
      endedAt={result?.at}
      icon={<Lightbulb className={ICON} />}
      label="Advisor"
      primary=""
      expanded={open}
      onToggle={status === "err" || hasInput || output ? () => setOpen((v) => !v) : undefined}
      body={
        <ToolErrorBody status={status} errorText={result?.text}>
          {hasInput && <ToolInputBlock rawText={tool.args_preview} />}
          {hidden ? (
            <p className="border-t border-surface-800 px-3 py-2 text-xs md:text-meta italic text-text-secondary">
              Reply hidden by the API
            </p>
          ) : (
            output && status !== "err" && <ToolOutputBlock text={output} prose />
          )}
        </ToolErrorBody>
      }
    />
  );
}

function lastEnd(agents: { endedAt: string | null }[]): string | undefined {
  return agents.reduce<string | undefined>(
    (last, a) => (a.endedAt && (!last || a.endedAt > last) ? a.endedAt : last),
    undefined,
  );
}

/** Claude's `Workflow` returns at once while the run goes on, so the card
 *  follows the run's background task and agents, not the call. */
export function WorkflowToolCard({ tool, result }: ToolCardProps) {
  const callStatus = statusFor(result);
  const run = useWorkflowRun(tool.id);
  const agents = useBackgroundAgentsFor(tool.id);
  const openPane = useOpenBackgroundAgentsPane();
  const args = useToolArgs(tool);
  const script = pickStr(args, "script");
  const live = workflowRunning(run, useBackgroundTasksContext(), agents);
  const running = agents.filter(isActiveAgent).length;
  const status = callStatus === "ok" && live ? "running" : callStatus;
  const [open, setOpen] = useToolCardExpansion(status);
  return (
    <CardChrome
      status={status}
      startedAt={tool.started_at}
      endedAt={live ? undefined : (run?.endedAt ?? lastEnd(agents) ?? result?.at)}
      icon={<Workflow className={ICON} />}
      label="workflow"
      primary={run?.name ?? agents[0]?.workflow?.name ?? (result ? "Workflow" : "Preparing workflow script")}
      meta={
        agents.length > 0 && (
          <span className={TABULAR_META}>
            {agents.length - running} of {agents.length} agents done
          </span>
        )
      }
      expanded={open}
      onToggle={() => setOpen((v) => !v)}
      body={
        <ToolErrorBody status={callStatus} errorText={result?.text}>
          {run?.summary && (
            <p className="border-t border-surface-800 px-3 py-2 text-xs md:text-meta text-text-secondary">
              {run.summary}
            </p>
          )}
          {agents.length > 0 && (
            <div className="border-t border-surface-800 px-3 py-2 text-xs md:text-meta">
              {workflowPhases(agents).map(({ phase, agents: phaseAgents }) => {
                const active = phaseAgents.filter(isActiveAgent).length;
                return (
                  <div key={phase} className="flex items-center gap-2 text-text-secondary">
                    <span className="min-w-0 flex-1 truncate">{phase || "Agents"}</span>
                    <span className="tabular-nums text-text-dim">
                      {active > 0 && `${active} running · `}
                      {phaseAgents.length - active} done
                    </span>
                  </div>
                );
              })}
              {openPane && (
                <button type="button" onClick={() => openPane()} className={`${BUTTON_INLINE} mt-1.5 self-start`}>
                  Open Background
                </button>
              )}
            </div>
          )}
          {script && <RawBlock label="input" text={script} />}
          {/* A role-marked tool may carry no script or run: keep its payload visible. */}
          {!script && !run && agents.length === 0 && (
            <>
              {tool.args_preview.trim() !== "" && <ToolInputBlock rawText={tool.args_preview} />}
              {result?.text && callStatus !== "err" && <ToolOutputBlock text={result.text} />}
            </>
          )}
        </ToolErrorBody>
      }
    />
  );
}

const FRONTMATTER_FIELDS = ["name", "type", "description"] as const;

/** Claude memory files touched through plain Read/Edit/Write. */
export function MemoryCard({ tool, result, hit }: ToolCardProps & { hit: MemoryHit }) {
  const status = statusFor(result);
  const [open, setOpen] = useToolCardExpansion(status);
  const args = useToolArgs(tool);
  // claude-agent-acp sends the written text only as a structured diff, not in the args.
  const diff = hit.verb === "recalled" ? undefined : tool.diffs?.find((d) => d.path === hit.path);
  const oldText = diff?.old_text ?? "";
  const newText = diff?.new_text ?? "";
  const showDiff = diff?.old_text != null;
  const content = useMemo<string>(
    () =>
      hit.verb === "recalled"
        ? (result?.text ?? "")
        : (pickStr(args, "new_string", "newString", "new_str", "content") ?? newText),
    [hit.verb, args, result?.text, newText],
  );
  const parsed = useMemo(() => (content ? parseMemoryFrontmatter(content) : null), [content]);
  const hasBody = showDiff || Boolean(content);
  const { adds, dels } = useMemo(
    () => (showDiff ? diffPair(oldText, newText) : { adds: 0, dels: 0 }),
    [showDiff, oldText, newText],
  );

  return (
    <CardChrome
      status={status}
      startedAt={tool.started_at}
      endedAt={result?.at}
      icon={<Brain className={ICON} />}
      label={hit.isIndex ? "Memory index" : "Memory"}
      primary={
        <>
          <span>{hit.isIndex && hit.verb === "recalled" ? "read index" : hit.verb}</span>
          <span className="ml-2 text-text-dim">· {hit.basename}</span>
        </>
      }
      meta={
        showDiff && status !== "err" ? (
          <span className="hidden md:inline text-[11px] md:text-meta">
            <span className="text-emerald-400">+{adds}</span> <span className="text-rose-400">−{dels}</span>
          </span>
        ) : (
          parsed?.type && <span className="hidden md:inline md:text-meta text-text-secondary">{parsed.type}</span>
        )
      }
      expanded={open}
      onToggle={status === "err" || hasBody ? () => setOpen((v) => !v) : undefined}
      body={
        <ToolErrorBody status={status} errorText={result?.text}>
          {showDiff && status !== "err" ? (
            <div className="border-t border-surface-800 bg-surface-950">
              <StringDiff oldText={oldText} newText={newText} filePath={hit.path} />
            </div>
          ) : hasBody && parsed && status !== "err" ? (
            <div className="border-t border-surface-800 bg-surface-950">
              {(parsed.name || parsed.description || parsed.type) && (
                <dl className="grid grid-cols-[auto_1fr] gap-x-3 gap-y-0.5 px-3 py-2 text-[11px] md:text-meta">
                  {FRONTMATTER_FIELDS.map(
                    (field) => parsed[field] && <FrontmatterRow key={field} field={field} value={parsed[field]} />,
                  )}
                </dl>
              )}
              {parsed.body && <HighlightedBlock text={parsed.body} language="markdown" maxLines={24} />}
            </div>
          ) : null}
        </ToolErrorBody>
      }
    />
  );
}

function FrontmatterRow({ field, value }: { field: string; value: string }) {
  return (
    <>
      <dt className="text-text-secondary">{field}</dt>
      <dd className="text-text-secondary">{value}</dd>
    </>
  );
}

/** Session-start memory load (claude-agent-acp `memory_recall`): loaded paths, or a synthesized summary. */
export function MemoryRecallCard({ tool, result }: ToolCardProps) {
  const status = statusFor(result);
  const recall = tool.memory_recall;
  const [open, setOpen] = useToolCardExpansion(status);

  if (!recall) return <GenericToolCard tool={tool} result={result} />;
  const paths = recall.paths ?? [];
  const synthesized = cleanRecalledMemory(recall.synthesized_text ?? "");
  const isSynthesize = recall.mode === "synthesize";
  const hasBody = isSynthesize ? synthesized.length > 0 : paths.length > 0;

  return (
    <CardChrome
      status={status}
      startedAt={tool.started_at}
      endedAt={result?.at}
      icon={<Brain className={ICON} />}
      label="Memory recall"
      primary={
        isSynthesize ? (
          <span>Synthesised memory</span>
        ) : (
          <>
            <span>Recalled</span>
            <span className="ml-2 text-text-dim">
              · {paths.length} {paths.length === 1 ? "memory" : "memories"}
            </span>
          </>
        )
      }
      expanded={open}
      onToggle={status === "err" || hasBody ? () => setOpen((v) => !v) : undefined}
      body={
        <ToolErrorBody status={status} errorText={result?.text}>
          {status !== "err" && hasBody ? (
            <div className="border-t border-surface-800 bg-surface-950 px-3 py-2">
              {isSynthesize ? (
                <div
                  data-testid="memory-recall-synthesized"
                  className="acp-markdown break-words text-[11px] md:text-meta text-text-secondary"
                >
                  <ReactMarkdown remarkPlugins={[remarkGfm]} skipHtml>
                    {synthesized}
                  </ReactMarkdown>
                </div>
              ) : (
                <ul
                  data-testid="memory-recall-paths"
                  className="space-y-0.5 text-[11px] md:text-meta text-text-secondary"
                >
                  {paths.map((p) => (
                    <li key={p} className="break-all font-mono">
                      {p}
                    </li>
                  ))}
                </ul>
              )}
            </div>
          ) : null}
        </ToolErrorBody>
      }
    />
  );
}

const PRESENTATION_ICONS: Record<string, LucideIcon> = {
  activity: Activity,
  brain: Brain,
  calendar: Calendar,
  "calendar-plus": CalendarPlus,
  "calendar-x": CalendarX,
  clock: Clock,
  plug: Plug,
  search: Search,
  send: Send,
  sparkles: Sparkles,
  square: Square,
  workflow: Workflow,
};

/** A generic header the agent or its profile described, for tools no dedicated card covers. */
export function PresentedToolCard({ tool, result }: ToolCardProps) {
  const status = statusFor(result);
  const [open, setOpen] = useToolCardExpansion(status);
  const args = useToolArgs(tool);
  const output = result?.text ?? "";
  const { icon, label, primary, chips, omit_args: omit } = tool.tool_presentation ?? {};
  const Icon = (icon && Object.hasOwn(PRESENTATION_ICONS, icon) ? PRESENTATION_ICONS[icon] : undefined) ?? Wrench;
  const hasRawInput = args
    ? Object.keys(args).some((k) => !isAcpBookkeepingKey(k) && !omit?.includes(k))
    : Boolean(tool.args_preview);
  const hasBody = hasRawInput || Boolean(output) || status === "err";

  return (
    <CardChrome
      status={status}
      icon={<Icon className={ICON} />}
      label={label ?? tool.name}
      primary={primary}
      meta={chips?.map((chip, i) => (
        <span key={`${i}-${chip}`} className={TABULAR_META}>
          {chip}
        </span>
      ))}
      expanded={open}
      onToggle={hasBody ? () => setOpen((v) => !v) : undefined}
      startedAt={tool.started_at}
      endedAt={result?.at}
      body={
        <ToolErrorBody status={status} errorText={result?.text}>
          {hasRawInput && <ToolInputBlock rawText={tool.args_preview} omit={omit} />}
          {output && status !== "err" && <ToolOutputBlock text={output} />}
        </ToolErrorBody>
      }
    />
  );
}
