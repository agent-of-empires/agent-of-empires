import type { Approval } from "../../lib/acpTypes";

/** Whether the approval answers through the agent's options; without labels there is nothing to list. */
export const isChoiceApproval = (approval: Approval) => approval.choice === true && (approval.options?.length ?? 0) > 0;

/** Whether a bare Deny can be honored: no answer list, and a reject option unless the agent sent none (the legacy trio). */
export const canDeclineApproval = (approval: Approval) =>
  !isChoiceApproval(approval) &&
  (!approval.options?.length || approval.options.some((o) => o.kind === "reject_once" || o.kind === "reject_always"));

/** The kind an approval's card names in its header, and the needs-you bar in its headline. */
export const approvalLabel = (approval: Approval) =>
  approval.destructive ? "Destructive action" : isChoiceApproval(approval) ? "Question" : "Approval needed";
