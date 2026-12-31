import type { Approval, ApprovalOptionKind } from "../../lib/acpTypes";

/** Whether the approval answers through the agent's options; without labels there is nothing to list. */
export const isChoiceApproval = (approval: Approval) => approval.choice === true && (approval.options?.length ?? 0) > 0;

/** An absent list is a legacy request (the full trio); an explicit empty list offers nothing. */
const offers = (approval: Approval, ...kinds: ApprovalOptionKind[]) =>
  !approval.options || approval.options.some((o) => kinds.includes(o.kind));

/** Whether Allow can be honored: an allow_once option. Allow never silently becomes a durable grant. */
export const canAllowOnce = (approval: Approval) => !isChoiceApproval(approval) && offers(approval, "allow_once");

/** Whether Always can be honored: an allow_always option. */
export const canAllowAlways = (approval: Approval) => !isChoiceApproval(approval) && offers(approval, "allow_always");

/** Whether a bare Deny can be honored: a reject option. */
export const canDeclineApproval = (approval: Approval) =>
  !isChoiceApproval(approval) && offers(approval, "reject_once", "reject_always");

/** The kind an approval's card names in its header, and the needs-you bar in its headline. */
export const approvalLabel = (approval: Approval) =>
  approval.destructive ? "Destructive action" : isChoiceApproval(approval) ? "Question" : "Approval needed";
