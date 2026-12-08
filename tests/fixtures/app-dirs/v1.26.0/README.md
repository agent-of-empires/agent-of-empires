# v1.26.0 app dir

The app dir as `aoe` v1.26.0 (commit `3ff3a297583df1ec7b44ff73dacfbef71bb05076`,
schema 63) wrote it. `migration_pipeline::frozen_v1_26_0_app_dir_upgrades_to_current_schema`
copies it into a temporary home and runs the current migrations over it.

## How it was produced

A throwaway example built against the v1.26.0 tag ran on Linux with a fresh
`HOME`. It ran that build's `run_migrations`, then wrote every file through
v1.26.0's own APIs: `update_config`, `update_profile_config`, `Storage::update`
(rows deserialized from JSON into v1.26.0's `Instance`), `update_app_state`,
`Lockfile::save` and `EventStore::record`. The three legacy event rows were
inserted with `events::insert_event` after checking that v1.26.0 decodes them.
Event `created_at` values were then fixed, and the database was checkpointed
to a single file in `DELETE` journal mode. The empty `profiles/main` directory
that build creates is not kept, because git does not store empty directories.

All paths are placeholders under `/placeholder`. Git does not keep file modes,
so the test restores the modes v1.26.0 used: `0600` files and a `0700`
`daemon` directory.

## Contents

| Profile | Id | Row |
| --- | --- | --- |
| default | `0126000000000001` | plain, group `frontend`, `favorited_at`, `sort_index` 0, `started_at`, `launch_resolved_executable` |
| default | `0126000000000002` | worktree `feature-x`, group `frontend`, `sort_index` 1 |
| default | `0126000000000003` | workspace with 2 repos, group `multi` |
| default | `0126000000000004` | archived, group `frontend` |
| default | `0126000000000005` | trashed, no group |
| work | `0126000000000006` | sandbox, group `sandboxed` |
| work | `0126000000000007` | structured view, group `sandboxed` |

- Groups: `default` has `frontend` and `multi` (collapsed); `work` has `sandboxed`.
- `config.toml`: theme `dracula`, `default_tool = "codex"`,
  `confirm_before_quit = false`, `favorites_first = true`,
  `restart_wake_message = "wake up"`, sound enabled with `on_start = "ping.wav"`.
- `profiles/work/config.toml`: `default_tool = "claude"`.
- `state.toml`: `group_by = "manual"`, `sort_order = "custom"`.
- `plugins.lock`: one plugin, `example.notes`.
- `acp_events.db`: 7 events for `0126000000000007`. Seqs 1 to 4 are recorded
  by v1.26.0. Seqs 5 to 7 use legacy shapes: `UserPromptSent` without
  `synthesized`, `PromptCapabilities` without `steering`, and
  `RateLimitAutoResumed` without `manual`. `acp_account_limits` holds a
  `weekly` estimate row in the pre-v065 shape and a `five_hour` row.
