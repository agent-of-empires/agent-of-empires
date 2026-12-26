# Diff View

The diff view reviews what a session changed: the files it touched and a syntax-highlighted diff for each. It exists in the TUI (`D` from the session list) and in the web dashboard (the session split on desktop, the right-panel picker on mobile).

![Reviewing a session's changed files in the web diff view](../assets/web/diff.png)

## What is compared

The diff runs against the base branch, resolved per repo: that repo's [base override](#base-override), then the branch its worktree was forked from, then `diff.default_branch`, then auto-detection. Auto-detection considers every configured remote, so a fork plus `upstream` layout compares against the branch point rather than a stale fork main. When the base resolves to a local branch strictly behind its `origin/` counterpart, the diff compares against the remote tip, so upstream commits you have not pulled are not shown as session changes.

Each entry carries a status letter: `A` added, `M` modified, `D` deleted, `R` renamed, `C` copied, `?` untracked, `U` unmerged. Binary files and files too large to render inline show a header and stats with no hunk body.

## In the TUI

| Key | Action |
|-----|--------|
| `j` / `k` or arrows | Move between files |
| `PgUp` / `PgDn`, wheel | Scroll the diff |
| `g` / `G` | Jump to top / bottom |
| `s` | Toggle split and unified layout |
| `b` | Change the base branch |
| `e` or `Enter` | Open the file in `$EDITOR` (vim or nano otherwise) |
| `y` | Copy the file's repo-relative path |
| `r` | Refresh |
| `?` / `Esc` | Help / close |

The diff refreshes automatically after you save and exit the editor.

Base changes save through the Daemon for the original session and profile. The TUI shows pending or rejected saves instead of writing local session storage. A stale selection, unavailable runtime, or read-only policy refuses the save. Reconnect and select the base again to retry; changes are not replayed automatically.

## In the web dashboard

The changed-files list has two layouts, toggled in its header: **flat** lists every path, **tree** nests them under collapsible directories with per-directory file counts and `+`/`-` stats. Arrow keys move the selection, left and right expand or collapse a directory, and Enter or Space opens a file. Per-repo collapse state persists to your web settings. Right-click a file or folder for **Copy relative path**. On a file, **Open file** opens its current working-tree copy in a new browser tab. It is disabled for deleted files.

The **Files** pane (in the menu beside the review panel button) shows the session's whole working directory as a folder tree, not just its git changes, so it lists files even in a non-git scratch session; see [the dashboard guide](web/dashboard.md) for what it can change. Right-click a file there for the same **Open file** and **Copy relative path** actions. A file picked there or in the diff list opens in the main area, where Markdown renders as HTML with a **Rendered** / **Raw** toggle. Files an agent cites that live outside the session's repo open only when that agent actually read or wrote them during this session: the dashboard cannot open an arbitrary host path.

### "Open file" and the raw route

**Open file** does not navigate the tab to the file. It fetches the raw bytes
through the authenticated client and hands them to the new tab as a blob URL,
because a bare navigation carries no auth token. The diff list reads
`GET /api/sessions/<id>/diff/file/raw?path=<repo-relative-path>`; the **Files**
pane reads `GET /api/sessions/<id>/file/raw`. Both responses:

- are capped at **50 MiB**; a larger file is answered `413 Payload Too Large`
  rather than being read into memory. The cap is enforced on the read itself,
  so a file that grows mid-request cannot slip past it;
- are confined, but not identically. The diff route is confined to the
  selected repo's worktree with no provenance fallback: an absolute path or a
  `..` segment is a `400`, and a file deleted from the worktree is a `404`. The
  **Files** pane is confined like the file viewer, so the session root, any
  workspace member and any file the agent read or wrote during this session
  open, and a path outside them is a `403`; the viewer opens an absolute
  path or a touched path outside the repo, which the diff route refuses;
- always carry `X-Content-Type-Options: nosniff`;
- are sent as `Content-Disposition: attachment` for every type a browser would
  not render in a tab, and additionally for every *scriptable* type (HTML, SVG,
  XML, and the JavaScript/ECMAScript family), which is also re-typed as
  `application/octet-stream`. Blob URLs drop `Content-Disposition`, so the
  dashboard saves the attachment itself under the file's own name. A scriptable
  artifact can therefore never become a document the dashboard's own origin
  renders.

Session artifacts written by an agent into the session's artifact directory
(`GET /api/sessions/<id>/artifacts/<path>`) are served under the same rules:
the same 50 MiB cap, the same `nosniff`, the same attachment-forcing, and
confinement to that session's artifact directory.

### Split view

Split layout shows old on the left and new on the right, with an aligned placeholder opposite a pure addition or deletion. The TUI stores the choice in `[diff].split_view`; the web dashboard stores it per browser (**Settings > Layout**). Both fall back to unified on a narrow pane.

### Diff comments (web)

The dashboard can annotate diff lines and send the comments to the agent as one prompt:

1. Click the `+` in a line's gutter to start a comment, and `+` on another line in the **same hunk** to extend the range. Clicking across a different hunk or the other side of the diff restarts the selection.
2. Write the comment (markdown supported); `Cmd/Ctrl+Enter` saves, `Esc` cancels. Saved comments render inline as editable cards.
3. A banner above the file list appears once you have one: **Send** (`Cmd/Ctrl+Shift+S`) opens a dialog with an editable intro, a preview of each comment with its captured snippet, and an outro. Comments clear on success unless you uncheck "Clear comments after sending".

Comments live in `localStorage` per session. If the agent edits a file so a range no longer matches, the comment moves to a stale-comments block with a `[stale]` chip; its captured snippet still goes to the agent. Both structured and terminal sessions can annotate. Structured sends use a typed ACP prompt and wake a dormant worker; terminal sends submit assembled markdown to the agent pane. Terminal input strips ESC characters before pasting, so source text cannot embed a bracketed-paste terminator. Send is disabled for archived or trashed sessions, and terminal sends are disabled in read-only mode. A failed send keeps comments and the dialog open for retry.

## Base override

Override the branch a repo diffs against when the eventual PR target differs from the project default (stacked PRs, a hotfix off `release/*`, a renamed branch). The override is sticky across restarts and changes only the comparison, never the worktree.

- **Web**: click the `vs <ref>` chip in the diff header and pick a branch, or reset to clear it. A [multi-repo workspace](multi-repo-workspaces.md) has one chip per repo group, listing that repo's branches.
- **TUI**: press `b` in the diff view.
- **CLI**: `aoe session set-base <session> <branch>`, or `--clear` to drop it. In a multi-repo workspace pass `--repo <name>`; without it the command lists the repos and exits.

## Configuration

```toml
[diff]
default_branch = "main"   # auto-detected when unset
context_lines = 3
split_view = false
```

To see the same changes while editing, use your editor's gutter integration: [vim-gitgutter](https://github.com/airblade/vim-gitgutter) or [vim-signify](https://github.com/mhinz/vim-signify), [git-gutter](https://github.com/emacsorphanage/git-gutter) for Emacs, [GitGutter](https://packagecontrol.io/packages/GitGutter) for Sublime Text. VS Code has it built in.
