import type { Approval } from "../../lib/acpTypes";

/** Whether the approval answers through the agent's options; without labels there is nothing to list. */
export const isChoiceApproval = (approval: Approval) => approval.choice === true && (approval.options?.length ?? 0) > 0;

/** Whether a bare Deny can be honored: no answer list, and a reject option unless the agent sent none (the legacy trio). */
export const canDeclineApproval = (approval: Approval) =>
  !isChoiceApproval(approval) &&
  (!approval.options?.length || approval.options.some((o) => o.kind === "reject_once" || o.kind === "reject_always"));

/** Whether Allow and Always can be honored: an allow option, unless the agent sent no options (the legacy trio). */
export const canAllowApproval = (approval: Approval) =>
  !approval.options?.length || approval.options.some((o) => o.kind === "allow_once" || o.kind === "allow_always");

/** The kind an approval's card names in its header, and the needs-you bar in its headline. */
export const approvalLabel = (approval: Approval) =>
  approval.destructive ? "Destructive action" : isChoiceApproval(approval) ? "Question" : "Approval needed";
