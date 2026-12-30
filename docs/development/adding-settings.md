# Adding a Setting

Settings are single-source: a field is declared once on its `Config` sub-struct, and the TUI, web dashboard, server validation, profile and repo overrides, and `config.toml` all derive from that declaration. A field with an open web or repo policy also needs an entry in the policy test's allowlist.

## Add a field

Add the field to the relevant `#[derive(SettingsSection)]` struct (in `src/session/config/mod.rs`, `src/sound/config.rs`, or `src/status_hooks.rs`) with a doc comment and a `#[setting(...)]` annotation:

```rust
/// Doc comment becomes the field's description on every surface.
#[serde(default)]
#[setting(label = "My setting", widget = "toggle", summary = "One line for users on what it does.")]
pub my_setting: bool,
```

In `src/session/config/settings_schema/registry.rs`, add fields allowed without web step-up to `WEB` and fields allowed in repo config to `REPO` in `web_and_repo_writable_settings_are_listed`. These exact allowlists make new open policies require an explicit choice. Web policies that require step-up or refuse writes need no `WEB` entry; fields refused in repo config need no `REPO` entry.

The `SettingsSection` derive turns it into a `FieldDescriptor` in `settings_schema::schema()` (its `default` comes from the section's `Default` impl), and from there the TUI builds its row (`src/tui/settings/fields.rs`), the web renders the matching control from `GET /api/settings/schema`, the server validates PATCH leaves against the field's `web_write` policy and `validation` rule, profile and repo overrides merge generically, and `config.toml` round-trips through serde. Run `cargo xtask gen-settings-keys` to refresh `web/src/lib/generated/settingsKeys.ts` (CI fails if it is stale; a renamed field then fails `tsc` wherever the dashboard still reads the old name), then `cargo test` and `cargo build --features web`; the field is live everywhere.

## Section and widget

The section comes from the struct's `#[setting_section(name = "...", category = "...")]`: `name` is the `[section]` table in `config.toml`, `category` adds a grouping term for command-palette search, and an optional `repo_default = "allow" | "deny"` sets the repo-config policy its fields inherit.

A new section struct needs two more entries: add it to `build_schema` in `settings_schema/registry.rs`, which every surface and the PATCH policy read, and add its section name to a page's `sections` in `settings_schema/layout.rs`. Use `tui_sections` instead when the web page intentionally uses bespoke controls and only the TUI renders the schema fields. Placement alone does not draw the web controls: a new web page needs its body in `SettingsView.tsx`, and an existing page that renders fixed sections (Defaults renders only `session` and `acp`; Sandbox renders only `sandbox`) also needs its body to render the new section.

`SETTINGS_GROUPS` in `settings_schema/layout.rs` is the shared page order, grouping, labels, aliases and section placement for both interfaces. The TUI reads it directly. Run `cargo xtask gen-settings-layout` after changing it to regenerate `web/src/lib/generated/settingsLayout.ts`; CI rejects a stale generated file. Do not maintain a second page list in either interface.

| Widget | Backing type | Control |
|--------|--------------|---------|
| `toggle` | `bool` | switch |
| `text` | `String` | text input (`multiline` / `mono` flags) |
| `optional_text` | `Option<String>` | text input that clears to unset |
| `number` | integer | number input (`min` / `max`) |
| `slider` | integer | slider (`min` / `max` / `step`) |
| `select` | string enum | radio rows when there are three or fewer options and each has a description, else a dropdown (`options = "value:Label,..."`; `value:Label:Description` adds a per-option description, no commas) |
| `list` | `Vec<String>` | add/remove list |
| `custom:<id>` | anything | a bespoke control, see below |

## Attributes

Beyond `label`, `desc` (defaults to the doc comment), `widget`, `options`, `min` / `max` / `step`, and `multiline` / `mono`:

- `summary`: one short line for users, served as `summary` from `GET /api/settings/schema` (omitted when unset). The web dashboard shows it under the label as the row's plain line, and a row without one shows only its label and key. The terminal app still shows the `description`. The doc comment stays the `description`, written for developers and the docs site. Write the label in sentence case with glossary terms ("Agent", "Session", "Structured view"), and the summary as what the setting does for the user, not how it is implemented.

- `web_tab`: a shared page id that overrides the section's page in the TUI, web settings search and the command palette (for example `web_tab = "layout"`). Earlier tab ids still resolve to their replacement pages, such as `panels` and `diff` to `layout`, and `terminal` to `web-terminal`. The settings view also moves the corresponding controls to Layout (`web` and `theme` fields), Web terminal (`web` fields), Worktrees (`session` fields), and Idle & sleep (`session` and `acp` fields). The legacy `panels` id still groups web panel switches within Layout. Other pages render their fixed sections. When the id is absent or unknown, the page follows the section, except for Trash fields in `session` (which resolve to Trash) and virtual `plugin:<id>` sections (which resolve to Plugins).

- `unit`, `zero` and `on_default` (number fields only): `unit` names what the value is stored in (`seconds`, `minutes`, `mib`, `percent`, or a count such as `columns`, `rows`, `events`, `tasks`, `sessions`, `files`, `lines`); the terminal app shows it after the value, and the web dashboard may show time and sizes in a larger unit but saves in this one. `zero` says what a stored 0 means when it is not an amount (`off`, `unlimited`, `forever`, `default`), so a client can offer a switch for it instead of explaining 0 in the summary; leave it out where 0 is an ordinary amount. `on_default` is the value a client fills in when the user leaves 0, required when the declared default is 0. A registry test in `registry.rs` lists every field that carries these.

- `platforms`: the OSes a setting works on, for one that does nothing elsewhere (`"macos"`, `"linux"` or `"macos,linux"`). The web dashboard tags the row "macOS and Linux" or "Linux only"; don't repeat it in the summary.

- `validate`: the server-authoritative check (`range:MIN[:MAX]`, `nonempty`, `memory_limit`, `volume_list`, `env_list`, `port_mapping_list`, `server_list`, `volume_ignore_list`, `capability_list`, `security_opt_list`, `network`, `systemd_slice`, `string_set`). `string_set` is for a list whose order has no meaning: a save may also send `{"add": [...], "remove": [...]}`, which the Daemon applies to the saved list. If none fits, add a `ValidationKind` variant and a `validate=` keyword; that one rule drives both the client UX validator and the server gate.
- `web`: `elevation:<reason>` (passphrase step-up to save from the web) or `local_only:<reason>` (a host-execution surface the server rejects and the dashboard never renders, such as a binary path or command argv). Omit for a plain allow.
- `repo`: `allow` or `deny`, defaulting to the section's `repo_default`. Global-only fields are never repo-settable.
- `category` supplies an additional grouping term for command-palette search without changing the page, `advanced` puts the field in its page's Advanced section, `tui_only` marks a field only the TUI reads so the web puts it in its page's Terminal app section (a page's only such row stays in its block, tagged "Terminal app only"), `web_only` marks a field only the web dashboard reads (both surfaces tag it "Web dashboard only", the TUI makes it read-only and points to the dashboard; it cannot be combined with `tui_only`), `restart` marks a field read once when an AoE process starts (the Daemon, the terminal app, or both), so a change applies after AoE restarts (both surfaces show a "Needs restart" tag; don't repeat it in the label, summary or doc comment), `global_only` shows it but makes it non-overridable per profile, and `skip` excludes it from the schema entirely.

## Custom widgets

For a field with no flat representation (a tagged enum, a float, a nested map), use `widget = "custom:<id>"` and register the id on **both** surfaces: `custom_value_from_json` / `custom_value_to_json` (plus the `validate()` and edit paths if needed) in `src/tui/settings/fields.rs`, and a component in `web/src/components/settings/customWidgets.tsx` wired into `customWidgetRegistry.ts`. An unregistered web id renders a visible "no control" placeholder rather than dropping the field silently.

Existing examples: `theme-name` (dynamic select plus repaint), `sound-volume` (a float slider), `logging-targets` (a per-target matrix), and `acp-defaults` (a validated JSON-object editor). For a cross-surface side effect after a save, pass `onAfterSave` to the web `SchemaSection`.

## What stays out of the schema

`#[setting(skip)]` is for fields that are not user-facing settings. Some things are deliberately unschematized:

- **`hooks`** has no `SettingsSection` at all. Hooks are arbitrary commands, so the hard exclusion is defense in depth against a future policy change making them web-writable.
- **`Config.environment`** is a root-level `Vec<String>` with no section, so it is TUI and `config.toml` only. Surfacing it would need a config-layout migration.
- **`keybinds`** is a root-level action-to-keys map, read by the TUI only and shown on a read-only TUI keys & live-send page built from `src/tui/home/keybinds.rs`, so it is `config.toml` only.
- **`mcp.toggles`** is a server-key-to-bool map with its own per-layer surfaces (global, Profile, Project, Session), so it has no `SettingsSection`. A profile's `[mcp.toggles]` merges per key over the global table.
- **`diff`** is schema-backed for the TUI, but the web Layout page's diff controls are intentionally client-local.
- **`telemetry`** is in the schema, but the web toggle uses a dedicated consent endpoint that records "has responded" and honors `DO_NOT_TRACK`.
- **`app_state`** is global-only runtime bookkeeping persisted to `state.toml` (see the [configuration reference](../guides/configuration.md#file-locations)). Read and write it through `update_app_state` / `AppStateConfig::load`, never `update_config`, which writes `config.toml` and strips `app_state` on save. Before adding a field shaped like this, reconsider whether it is a setting at all.

A plugin declares its own settings in its `aoe-plugin.toml` instead, and the host turns each into a virtual `plugin:<id>` schema section that renders and validates through the same path.

Renaming or relocating a stored field is a breaking change to `config.toml`, so route it through a migration in `src/migrations/` rather than an inline fallback.

## Tests

The schema, server policy, and validators have unit tests under `src/session/config/settings_schema/`. A setting on an existing widget needs no test that it can be edited and saved; new behavior it controls is a feature and needs its main-path test. A new custom widget needs one in the TUI and one on the web (`web/src/components/settings/__tests__/customWidgets.test.tsx`) that an edited value is saved in the stored shape. For anything else, see "When a test is worth having" in `AGENTS.md`; `web/AGENTS.md` says when `web/tests/coverage-matrix.json` changes.
