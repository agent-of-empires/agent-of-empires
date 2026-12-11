import type { Approval } from "../../lib/acpTypes";

/** Whether the approval answers through the agent's options; without labels there is nothing to list. */
export const isChoiceApproval = (approval: Approval) => approval.choice === true && (approval.options?.length ?? 0) > 0;

/** The kind an approval's card names in its header, and the needs-you bar in its headline. */
export const approvalLabel = (approval: Approval) =>
  approval.destructive ? "Destructive action" : isChoiceApproval(approval) ? "Question" : "Approval needed";
