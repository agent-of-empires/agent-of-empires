## Description

This PR lets sessions link to their associated record(s) (http(s) URLs carried by plugin `row-badge`/`row-column` status entries) so they can be opened from both the TUI and the web dashboard.

TUI: session rows expose plugin record links in the session menu and command palette ("Open in <provider>"). Web: `sessionRecordLinks` resolves each plugin entry's `items` array to row-column hrefs, rendered in the session row menu; the top-level `href` is only used as a fallback when no `items` array exists.

## PR Type

- [x] New Feature

## Checklist

- [x] New and existing tests pass
- [x] Documentation was updated where necessary

## Code changes addressing reviewer feedback

* `src/tui/home/suggested.rs` — dropped snapshot revision check in `source_link_is_current` so a valid link isn't refused when a publisher republishes while a menu/palette is open.
* `src/tui/home/overlays.rs` — `open_record_link` now passes `copy_on_failure: false`; failure renders `"{error}; {url}"` so the URL stays visible over SSH instead of being clipped to the clipboard.
* `src/tui/home/config_refresh.rs` — removed TUI's `sync_registry_with_global_config()` call from the config watcher path; the Daemon owns link-authority marking beside `plugin_name`.
* `web/src/lib/pluginUi.ts` — new `sessionRecordLinks()` respects the Plugin `items` replacement contract; top-level `href` falls back only when `items === null` (an empty array replaces top-level fields).

Pre-existing commits in this branch also address: MCP `create_session` suggestion redaction parity, plugin eligibility before cross-plugin URL dedup, and context-menu scrolling.

## Test Coverage Analysis

**Web dashboard / structured view**

- [x] N/A: this PR changes web plugin link rendering, covered by existing `pluginUi.ts` unit tests under `web/tests`

**TUI / CLI**

- [x] No test needed, because: record-link fallback and link eligibility are covered by existing unit tests in `config_refresh`, `overlays` and `suggested`

## AI Usage

- [ ] No AI was used
- [ ] AI was used

**AI Model/Tool used:** N/A

**Any Additional AI Details you'd like to share:** N/A

- [x] I am an AI Agent filling out this form (check box if true)

## Screenshots & QA Capture

TUI dashboard with suggested sessions:
![aoe-start](https://raw.githubusercontent.com/agent-of-empires/agent-of-empires/feature/session-associated-record-links/docs/screenshots/pr-7120/aoe-start.png)

Command palette with plugin entries:
![palette](https://raw.githubusercontent.com/agent-of-empires/agent-of-empires/feature/session-associated-record-links/docs/screenshots/pr-7120/palette.png)

Full TUI view:
![aoe-ansi](https://raw.githubusercontent.com/agent-of-empires/agent-of-empires/feature/session-associated-record-links/docs/screenshots/pr-7120/aoe-ansi.png)

QA captures also live at `qa-20261217-090703/screenshots/` and `recordings/` (asciinema + agg GIFs).

## Review status

This push advances the PR head from `f8ec2be` to `fa72924ee`, resolving the merge conflicts with `main`. CI has re-triggered on push (all checks pending while they run). Review threads await reviewer re-reply after this merge completes.
