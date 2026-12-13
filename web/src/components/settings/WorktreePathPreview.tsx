import {
  PREVIEW_BRANCH,
  PREVIEW_REPO,
  PREVIEW_SESSION_ID,
  previewWorktreePath,
  usesSessionId,
} from "../../lib/worktreePathPreview";

const VALUE = "rounded border border-surface-700 bg-surface-800 px-1 font-mono text-[12px] text-text-primary";

/** Where a worktree lands for a sample repository and branch, as the path template reads now. */
export function WorktreePathPreview({ template }: { template: string }) {
  return (
    <>
      For <code className={VALUE}>{PREVIEW_REPO}</code> on <code className={VALUE}>{PREVIEW_BRANCH}</code>
      {usesSessionId(template) && (
        <>
          {" "}
          in Session <code className={VALUE}>{PREVIEW_SESSION_ID}</code>
        </>
      )}{" "}
      → <code className={`${VALUE} whitespace-pre-wrap break-all`}>{previewWorktreePath(template)}</code>
    </>
  );
}
