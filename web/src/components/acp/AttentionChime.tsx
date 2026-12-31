import { useApprovalSound } from "../../hooks/useApprovalSound";

interface Props {
  sessionId: string;
  approvals: number;
  elicitations: number;
  /** A hidden session's view: nothing chimes. */
  muted?: boolean;
}

/** Chimes once when pending approvals plus questions go from zero to some. */
export function AttentionChime({ sessionId, approvals, elicitations, muted }: Props): null {
  useApprovalSound(approvals + elicitations, sessionId, muted);
  return null;
}
