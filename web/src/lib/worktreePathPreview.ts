/** Sample values the Worktrees page fills into `worktree.path_template` to show where a worktree lands. */
export const PREVIEW_REPO = "my-app";
export const PREVIEW_BRANCH = "fix-login";
/** `{session-id}` is the first 8 characters of the Session's id. */
export const PREVIEW_SESSION_ID = "1a2b3c4d";

const VALUES: Record<string, string> = {
  "{repo-name}": PREVIEW_REPO,
  "{branch}": PREVIEW_BRANCH,
  "{session-id}": PREVIEW_SESSION_ID,
};

/** The template with its placeholders filled, in one pass as the Daemon does. `~` and `$VAR` stay as written: they
 *  name the host's values, which the browser doesn't know. */
export function previewWorktreePath(template: string): string {
  return template.replace(/\{(?:repo-name|branch|session-id)\}/g, (p) => VALUES[p]!);
}

export function usesSessionId(template: string): boolean {
  return template.includes("{session-id}");
}
