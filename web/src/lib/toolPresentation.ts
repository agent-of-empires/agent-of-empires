// Parse the `_aoe_tool_presentation` payload AcpRuntime passes through tool-call args.

import { parseJsonObject } from "./acpArgs";
import type { ToolPresentation } from "./acpTypes";

const str = (v: unknown) => (typeof v === "string" && v !== "" ? v : undefined);

/** Undefined for anything not shaped like a ToolPresentation, so a card never sees bad types. */
export function asToolPresentation(value: unknown): ToolPresentation | undefined {
  if (!value || typeof value !== "object" || Array.isArray(value)) return undefined;
  const o = value as Record<string, unknown>;
  const chips = Array.isArray(o.chips) ? o.chips.filter((c): c is string => typeof c === "string" && c !== "") : [];
  const role = o.role === "todo_list" || o.role === "workflow" ? o.role : undefined;
  const omitArgs = Array.isArray(o.omit_args) ? o.omit_args.filter((a): a is string => typeof a === "string") : [];
  return {
    ...(str(o.icon) && { icon: str(o.icon) }),
    ...(str(o.label) && { label: str(o.label) }),
    ...(str(o.primary) && { primary: str(o.primary) }),
    ...(chips.length > 0 && { chips }),
    ...(role && { role }),
    ...(omitArgs.length > 0 && { omit_args: omitArgs }),
    ...(o.output_format === "markdown" && { output_format: "markdown" as const }),
    ...(o.synthesized === true && { synthesized: true as const }),
  };
}

/** Parsed args first, raw `argsText` JSON as fallback. */
export function pickToolPresentation(
  args: Record<string, unknown> | undefined | null,
  argsText: string | undefined,
): ToolPresentation | undefined {
  return (
    asToolPresentation(args?._aoe_tool_presentation) ??
    asToolPresentation(argsText ? parseJsonObject(argsText)?._aoe_tool_presentation : undefined)
  );
}
