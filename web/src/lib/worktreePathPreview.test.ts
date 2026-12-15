import { describe, expect, it } from "vitest";
import { previewWorktreePath } from "./worktreePathPreview";

describe("previewWorktreePath", () => {
  // As the Daemon's expand_env resolves them: one pass, host references kept as written.
  it.each([
    ["../{repo-name}-worktrees/{branch}", "../my-app-worktrees/fix-login"],
    ["~/wt/{repo-name}/{branch}-{session-id}", "~/wt/my-app/fix-login-1a2b3c4d"],
    ["$HOME/wt/{branch}", "$HOME/wt/fix-login"],
    ["${XDG_CACHE_HOME}/wt/{branch}", "${XDG_CACHE_HOME}/wt/fix-login"],
    ["${branch}/{branch}", "${branch}/fix-login"],
    ["$branch/{branch}", "$branch/fix-login"],
    ["$${branch}", "$fix-login"],
    ["$$/{branch}", "$/fix-login"],
    ["price-$$USD/{branch}", "price-$USD/fix-login"],
    ["$1/$-{branch}", "$1/$-fix-login"],
    ["../My  Worktrees/{branch}", "../My  Worktrees/fix-login"],
    ["{unknown}/{branch}", "{unknown}/fix-login"],
  ])("%s previews as %s", (template, want) => {
    expect(previewWorktreePath(template)).toBe(want);
  });
});
