import type { Approval, Elicitation } from "../../lib/acpTypes";
import { humanizePermissionTitle } from "../../lib/acpArgs";

export type NeedsYouItem =
  | { kind: "approval" | "plan"; nonce: string; label: string; title: string; requestedAt: number; approval: Approval }
  | {
      kind: "question" | "link";
      nonce: string;
      label: string;
      title: string;
      requestedAt: number;
      elicitation: Elicitation;
    };

const at = (iso: string) => {
  const t = Date.parse(iso);
  return Number.isNaN(t) ? Number.POSITIVE_INFINITY : t;
};

/** Every pending request, oldest first across kinds; a tie keeps approvals before questions, each in arrival order. */
export function needsYouItems(approvals: Approval[], elicitations: Elicitation[]): NeedsYouItem[] {
  const items: NeedsYouItem[] = [
    ...approvals.map((approval): NeedsYouItem => {
      const title = humanizePermissionTitle(approval.tool_call.name);
      if (approval.plan)
        return {
          kind: "plan",
          nonce: approval.nonce,
          label: "Plan ready",
          title,
          requestedAt: at(approval.requested_at),
          approval,
        };
      const choice = approval.choice === true && (approval.options?.length ?? 0) > 0;
      const label = approval.destructive ? "Destructive action" : choice ? "Question" : "Approval needed";
      return {
        kind: "approval",
        nonce: approval.nonce,
        label,
        title,
        requestedAt: at(approval.requested_at),
        approval,
      };
    }),
    ...elicitations.map((elicitation): NeedsYouItem => {
      const title = elicitation.title?.trim() || elicitation.message;
      return elicitation.mode === "url"
        ? {
            kind: "link",
            nonce: elicitation.nonce,
            label: "Link requested",
            title,
            requestedAt: at(elicitation.requested_at),
            elicitation,
          }
        : {
            kind: "question",
            nonce: elicitation.nonce,
            label: "Question",
            title,
            requestedAt: at(elicitation.requested_at),
            elicitation,
          };
    }),
  ];
  return items
    .map((item, i) => ({ item, i }))
    .sort((a, b) => a.item.requestedAt - b.item.requestedAt || a.i - b.i)
    .map(({ item }) => item);
}
