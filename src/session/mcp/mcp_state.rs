//! Drift store for the unified MCP surface (#1996).
//!
//! AoE keeps no live daemon state for MCP servers, so "what AoE last knew about
//! a server" must be persisted. `<app_dir>/mcp_state.json` records, per agent
//! and native config file, the last-seen definition of every server read from
//! it. On each surface open, the current native config is reconciled against
//! this snapshot to detect drift:
//!
//! - a server whose definition CHANGED since the snapshot is a conflict the user
//!   resolves (feature C);
//! - a server that DISAPPEARED from the native config is kept in AoE's view and
//!   flagged (keep-on-removal, feature D), rather than silently dropped;
//! - a server that is NEW (present in native, absent from the snapshot) is
//!   adopted silently and recorded, so a first-ever open raises zero conflicts.
//!
//! The store holds the FULL, unredacted definition (env and header values
//! included): keep-on-removal and "AoE wins" must be able to reconstruct a
//! working server, which a redacted snapshot or a bare fingerprint cannot. The
//! file therefore carries the same secrets the user already keeps in plaintext
//! in `mcp.json` and the agents' own configs; it is written owner-only and
//! redacted at every DISPLAY edge (see [`super::mcp_model::RedactedMcpServer`]),
//! never on disk. AoE writes only this store and its own `mcp.json`; it never
//! writes back to an agent-native config (sync is native -> AoE only).
//!
//! Concurrent surface opens serialize through an exclusive file lock, mirroring
//! the repo trust store (`repo_config::trust_repo`).

use std::collections::BTreeMap;
use std::path::PathBuf;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use super::mcp_model::NativeRead;
use super::project_mcp::ProjectMcpServer;

type Snapshot = BTreeMap<String, ProjectMcpServer>;

/// On-disk shape of `<app_dir>/mcp_state.json`. A missing file is an empty state.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct McpState {
    /// Last-seen native snapshot: agent key -> native config file -> server name.
    #[serde(default)]
    store_snapshots: BTreeMap<String, BTreeMap<String, Snapshot>>,
    /// Kept on write, so state a migration could not move is not lost.
    #[serde(flatten)]
    unknown: BTreeMap<String, serde_json::Value>,
}

impl McpState {
    fn snapshot_mut(&mut self, agent: &str, store: &str) -> Option<&mut Snapshot> {
        self.store_snapshots.get_mut(agent)?.get_mut(store)
    }

    fn forget(&mut self, agent: &str, store: &str, name: &str) {
        if let Some(stores) = self.store_snapshots.get_mut(agent) {
            if let Some(snapshot) = stores.get_mut(store) {
                snapshot.remove(name);
                if snapshot.is_empty() {
                    stores.remove(store);
                }
            }
            if stores.is_empty() {
                self.store_snapshots.remove(agent);
            }
        }
    }
}

/// A server whose agent-native definition diverged from AoE's last-seen
/// snapshot. The user resolves which side wins (feature C); AoE never writes the
/// native file, so resolving "AoE wins" persists into the global `mcp.json`
/// instead (via the override writer added for keep/resolve actions).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpConflict {
    pub agent: String,
    /// The native config file both sides belong to.
    pub store: String,
    /// AoE's last-seen definition (the snapshot side).
    pub previous: ProjectMcpServer,
    /// What the native config holds right now (the native side).
    pub current: ProjectMcpServer,
}

impl McpConflict {
    /// Optimistic-concurrency token binding BOTH sides of the conflict as this
    /// surface saw them: the AoE snapshot side (`previous`) and the native side
    /// (`current`). [`resolve_conflict`] rejects the resolution as stale if this
    /// token no longer matches the freshly reconciled conflict, so a change to
    /// EITHER side after the surface captured the token, another surface
    /// re-baselining the snapshot, or the native config changing again, is caught
    /// rather than silently applying the user's old decision to new state.
    pub fn fingerprint(&self) -> String {
        super::project_mcp::fingerprint(&[self.previous.clone(), self.current.clone()])
    }
}

/// Which side wins a conflict resolution (feature C).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConflictWinner {
    /// Keep AoE's last-seen definition: promote it into the global `mcp.json`
    /// (where it outranks native) so it keeps forwarding unchanged.
    Aoe,
    /// Accept the native config's current definition: just re-baseline the
    /// snapshot to it. The native definition then forwards on its own.
    Native,
}

/// Outcome of a conflict resolution.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolveStatus {
    /// The resolution was applied.
    Applied,
    /// The on-disk snapshot changed since the surface opened the modal (another
    /// surface resolved this conflict first); nothing was changed. The caller
    /// should refetch and re-prompt rather than blindly overwrite.
    Stale,
}

/// Outcome of reconciling one agent's native config against the snapshot.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct McpReconcile {
    /// Servers whose definition changed since the snapshot: conflicts (C).
    pub conflicts: Vec<McpConflict>,
    /// Servers gone from the native config since the snapshot, kept in AoE's
    /// view rather than silently dropped (keep-on-removal, D). The full last-seen
    /// definition, so the surface can still show (and the user can still keep)
    /// the server.
    pub removed: Vec<ProjectMcpServer>,
    /// True when drift detection was PAUSED for this agent because the native
    /// read skipped a malformed entry: a server that failed to parse must not be
    /// reported as "removed" (it is still in the file, just unreadable), so the
    /// snapshot is left untouched and no conflicts/removals are reported.
    pub paused: bool,
}

/// Path to the drift store. Profiles that read the same native file share its
/// snapshot.
fn mcp_state_path() -> Result<PathBuf> {
    Ok(crate::session::get_app_dir()?.join("mcp_state.json"))
}

/// Reconcile one agent's CURRENT native read against that file's snapshot,
/// updating the snapshot and returning the drift the surface must show.
///
/// Write policy: NEW servers are adopted into the snapshot immediately (so the
/// next open does not re-report them), and unchanged servers stay. Conflicting
/// and removed servers KEEP their old snapshot value (the AoE side), pending an
/// explicit user resolution, so the same drift surfaces on every open until the
/// user acts. If the native read skipped a malformed entry, drift detection is
/// paused and the snapshot is left completely untouched. Native definitions
/// disabled by their agent remain in `read.servers`, so toggling enabled state
/// alone is neither a removal nor a definition conflict.
///
/// The whole read-modify-write runs under an exclusive lock so concurrent
/// surface opens (e.g. web and TUI) cannot clobber each other's snapshot.
pub fn reconcile_agent(agent: &str, read: &NativeRead) -> Result<McpReconcile> {
    if !read.skipped.is_empty() {
        tracing::warn!(
            target: "acp.mcp",
            agent = %agent,
            skipped = read.skipped.len(),
            "native MCP config has malformed entries; pausing drift detection for this agent"
        );
        return Ok(McpReconcile {
            paused: true,
            ..Default::default()
        });
    }

    // No file to key the definitions by.
    if read.store.is_empty() {
        return Ok(McpReconcile::default());
    }

    let current: BTreeMap<String, ProjectMcpServer> = read
        .servers
        .iter()
        .map(|s| (s.name.clone(), s.clone()))
        .collect();

    with_locked_state(|state| {
        let snapshot = state
            .store_snapshots
            .entry(agent.to_string())
            .or_default()
            .entry(read.store.clone())
            .or_default();

        let mut conflicts = Vec::new();
        for (name, cur) in &current {
            if let Some(prev) = snapshot.get(name) {
                if prev != cur {
                    conflicts.push(McpConflict {
                        agent: agent.to_string(),
                        store: read.store.clone(),
                        previous: prev.clone(),
                        current: cur.clone(),
                    });
                }
            }
        }

        let removed: Vec<ProjectMcpServer> = snapshot
            .iter()
            .filter(|(name, _)| !current.contains_key(*name))
            .map(|(_, def)| def.clone())
            .collect();

        // Adopt new servers (present in native, absent from snapshot). Unchanged
        // servers already match. Conflicts and removals deliberately keep their
        // old snapshot value until the user resolves them.
        for (name, cur) in &current {
            snapshot.entry(name.clone()).or_insert_with(|| cur.clone());
        }

        McpReconcile {
            conflicts,
            removed,
            paused: false,
        }
    })
}

/// Keep a server that was removed from a native config (feature D): promote its
/// last-seen definition (held in the snapshot) into the global `mcp.json` so it
/// keeps forwarding as `global`, then forget the snapshot entry so it stops
/// being reported as kept-on-removal. By NAME so every surface can call it
/// (the web client never holds the unredacted definition). Returns `false` if
/// no such kept entry exists (already kept or dropped by another surface), or
/// `native`, the store's current read, has the server again: a Keep from an old
/// list would otherwise promote the old definition over the one added back. A
/// malformed entry the read skipped counts as added back too.
/// `None` when the native file could not be read, which does not block a Keep.
/// One locked step (drift store, then global `mcp.json`), so a concurrent drop
/// cannot land in between; a failed global write leaves the entry keepable.
pub fn keep_removed(
    agent: &str,
    store: &str,
    name: &str,
    native: Option<&NativeRead>,
) -> Result<bool> {
    let added_back = native.is_some_and(|read| {
        read.servers.iter().any(|server| server.name == name)
            || read.skipped.iter().any(|skipped| skipped == name)
    });
    if added_back {
        return Ok(false);
    }
    let kept = with_promotion(name, |state, promoted| {
        let Some(def) = state.snapshot_mut(agent, store).and_then(|m| m.get(name)) else {
            return Ok(false);
        };
        super::mcp_overrides::promote_global_server(def)?;
        *promoted = true;
        state.forget(agent, store, name);
        Ok::<_, super::mcp_overrides::McpWriteError>(true)
    })??;
    Ok(kept)
}

/// Drop a server from a store's snapshot. Finalizes a keep-on-removal "drop"
/// decision. The server stops being reported as kept-on-removal on the next open.
/// A no-op if already gone.
pub fn forget_native(agent: &str, store: &str, name: &str) -> Result<()> {
    with_locked_state(|state| state.forget(agent, store, name))
}

/// Resolve a conflict between AoE's snapshot and the native config (feature C).
///
/// `expected_fingerprint` is the optimistic-concurrency token the surface
/// captured when it opened the modal ([`McpConflict::fingerprint`]), binding
/// BOTH the snapshot (`previous`) and native (`current`) sides. The caller is
/// expected to pass a freshly reconciled `conflict`; if its token no longer
/// matches `expected_fingerprint`, either side moved since the surface captured
/// it (the native config changed again, or another surface re-baselined the
/// snapshot), so nothing changes and [`ResolveStatus::Stale`] is returned. Under
/// the store lock this is re-checked against the on-disk snapshot to close the
/// window between the caller's reconcile and this write. For
/// [`ConflictWinner::Aoe`] the AoE-side definition is then promoted into the
/// global `mcp.json`; only once that succeeds is the snapshot re-baselined to the
/// native definition. AoE never writes the native config either way.
///
/// Lock order: the drift store, then the global `mcp.json`.
pub fn resolve_conflict(
    conflict: &McpConflict,
    winner: ConflictWinner,
    expected_fingerprint: &str,
) -> Result<ResolveStatus> {
    let name = conflict.current.name.clone();

    // The token binds both sides of the conflict as the surface saw them.
    // Recompute from the freshly reconciled conflict the caller passed: if
    // either side moved since the token was captured, it no longer matches and
    // the resolution is stale (the user's decision was made against old state).
    if conflict.fingerprint() != expected_fingerprint {
        return Ok(ResolveStatus::Stale);
    }

    // An error leaves the snapshot alone, so the conflict stays open.
    let applied = with_promotion(&name, |state, promoted| {
        let Some(entry) = state
            .snapshot_mut(&conflict.agent, &conflict.store)
            .and_then(|snapshot| snapshot.get_mut(&name))
            .filter(|entry| **entry == conflict.previous)
        else {
            return Ok(false);
        };
        if winner == ConflictWinner::Aoe {
            super::mcp_overrides::promote_global_server(&conflict.previous)?;
            *promoted = true;
        }
        *entry = conflict.current.clone();
        Ok::<_, super::mcp_overrides::McpWriteError>(true)
    })??;

    Ok(if applied {
        ResolveStatus::Applied
    } else {
        ResolveStatus::Stale
    })
}

/// The global `mcp.json` write landed and the drift store write after it failed.
#[derive(Debug, thiserror::Error)]
#[error("\"{0}\" was promoted but mcp_state.json was not updated")]
pub struct ChoiceNotRecorded(pub String);

/// [`with_locked_state`] for a closure that sets the flag once it has promoted `name`.
fn with_promotion<R>(name: &str, f: impl FnOnce(&mut McpState, &mut bool) -> R) -> Result<R> {
    let mut promoted = false;
    with_locked_state(|state| f(state, &mut promoted)).map_err(|error| {
        if promoted {
            error.context(ChoiceNotRecorded(name.to_string()))
        } else {
            error
        }
    })
}

/// Commit under the sidecar lock, preserving peer edits and owner-only secrets.
fn with_locked_state<R>(f: impl FnOnce(&mut McpState) -> R) -> Result<R> {
    let path = mcp_state_path()?;
    crate::session::storage::LockedDataFile::open(&path)?
        .update(
            |content| serde_json::from_str(content).context("parsing mcp_state.json"),
            |state| Ok(serde_json::to_string_pretty(state)?),
            |state| Ok::<_, anyhow::Error>(f(state)),
        )?
        .map(|(result, _)| result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::mcp::project_mcp::parse_standard_mcp_servers;

    /// Keep the HOME-derived drift store isolated until the test finishes.
    fn set_tmp_home() -> crate::session::test_support::AppDirGuard {
        crate::session::test_support::isolate_app_dir()
    }

    fn read(json: &str) -> NativeRead {
        NativeRead {
            servers: parse_standard_mcp_servers(json).unwrap(),
            disabled_names: Default::default(),
            skipped: Vec::new(),
            store: "store".to_string(),
        }
    }

    fn make_conflict(agent: &str) -> McpConflict {
        reconcile_agent(
            agent,
            &read(r#"{ "mcpServers": { "fs": { "command": "old" } } }"#),
        )
        .unwrap();
        let r = reconcile_agent(
            agent,
            &read(r#"{ "mcpServers": { "fs": { "command": "new" } } }"#),
        )
        .unwrap();
        assert_eq!(r.conflicts.len(), 1);
        r.conflicts.into_iter().next().unwrap()
    }

    #[test]
    #[serial_test::serial]
    fn resolve_conflict_aoe_wins_promotes_to_global_and_clears() {
        let _home = set_tmp_home();
        let state_path = mcp_state_path().unwrap();
        std::fs::create_dir_all(state_path.parent().unwrap()).unwrap();
        std::fs::write(&state_path, r#"{ "native_snapshots": 1 }"#).unwrap();
        let conflict = make_conflict("claude");
        let state = std::fs::read_to_string(&state_path).unwrap();
        assert!(state.contains("native_snapshots"), "{state}");
        let fp = conflict.fingerprint();
        let status = resolve_conflict(&conflict, ConflictWinner::Aoe, &fp).unwrap();
        assert_eq!(status, ResolveStatus::Applied);

        // AoE's old definition is promoted into global mcp.json.
        let app_dir = crate::session::get_app_dir().unwrap();
        let global = crate::session::mcp::mcp_model::load_global_mcp_servers(&app_dir).unwrap();
        assert_eq!(global.len(), 1);
        assert!(matches!(&global[0].transport,
            crate::session::mcp::project_mcp::ProjectMcpTransport::Stdio { command, .. } if command == "old"));

        // Conflict no longer surfaces (snapshot re-baselined to native).
        let r = reconcile_agent(
            "claude",
            &read(r#"{ "mcpServers": { "fs": { "command": "new" } } }"#),
        )
        .unwrap();
        assert!(r.conflicts.is_empty());
    }

    fn write_managed_fs() -> (std::path::PathBuf, String) {
        let path = crate::session::get_app_dir().unwrap().join("mcp.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let managed = r#"{ "mcpServers": { "fs": { "command": "bundle",
            "_aoe": {"managed_by": "cityhall"} } } }"#
            .to_string();
        std::fs::write(&path, &managed).unwrap();
        (path, managed)
    }

    #[test]
    #[serial_test::serial]
    fn a_stale_aoe_resolve_writes_no_global_config() {
        let _home = set_tmp_home();
        let conflict = make_conflict("claude");
        forget_native("claude", "store", "fs").unwrap();

        let fp = conflict.fingerprint();
        let status = resolve_conflict(&conflict, ConflictWinner::Aoe, &fp).unwrap();

        assert_eq!(status, ResolveStatus::Stale);
        let app_dir = crate::session::get_app_dir().unwrap();
        assert!(!app_dir.join("mcp.json").exists());
    }

    #[test]
    #[serial_test::serial]
    fn a_store_write_failing_after_promotion_says_so_and_can_be_retried() {
        use std::os::unix::fs::PermissionsExt;
        if nix::unistd::geteuid().is_root() {
            return; // root writes into a read-only directory
        }
        let _home = set_tmp_home();
        let conflict = make_conflict("claude");
        // Only the drift store's directory is read-only, so the global write lands.
        let path = mcp_state_path().unwrap();
        let dir = path.with_file_name("ro");
        std::fs::create_dir(&dir).unwrap();
        std::fs::rename(&path, dir.join("state")).unwrap();
        std::os::unix::fs::symlink(dir.join("state"), &path).unwrap();
        drop(crate::session::LockedDataFile::open(&path).unwrap());
        let mode = |m| std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(m)).unwrap();
        let fp = conflict.fingerprint();

        mode(0o500);
        let failed = resolve_conflict(&conflict, ConflictWinner::Aoe, &fp);
        mode(0o700);

        let error = failed.unwrap_err();
        assert!(
            error.downcast_ref::<ChoiceNotRecorded>().is_some(),
            "{error:?}"
        );
        let retried = resolve_conflict(&conflict, ConflictWinner::Aoe, &fp).unwrap();
        assert_eq!(retried, ResolveStatus::Applied);
    }

    #[test]
    #[serial_test::serial]
    fn keep_refuses_to_replace_a_different_global_server() {
        let _home = set_tmp_home();
        reconcile_agent(
            "claude",
            &read(r#"{ "mcpServers": { "fs": { "command": "a" } } }"#),
        )
        .unwrap();
        let path = crate::session::get_app_dir().unwrap().join("mcp.json");
        let global = r#"{ "mcpServers": { "fs": { "command": "b" } } }"#;
        std::fs::write(&path, global).unwrap();

        let err = keep_removed("claude", "store", "fs", None).unwrap_err();
        assert!(matches!(
            err.downcast_ref::<crate::session::mcp::mcp_overrides::McpWriteError>(),
            Some(crate::session::mcp::mcp_overrides::McpWriteError::Exists(_))
        ));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), global);
        let r = reconcile_agent("claude", &read(r#"{ "mcpServers": {} }"#)).unwrap();
        assert_eq!(r.removed.len(), 1);
    }

    #[test]
    #[serial_test::serial]
    fn keep_refuses_a_server_added_back_to_the_native_config() {
        let _home = set_tmp_home();
        reconcile_agent(
            "claude",
            &read(r#"{ "mcpServers": { "fs": { "command": "old" } } }"#),
        )
        .unwrap();
        reconcile_agent("claude", &read(r#"{ "mcpServers": {} }"#)).unwrap();
        let back = read(r#"{ "mcpServers": { "fs": { "command": "new" } } }"#);

        assert!(!keep_removed("claude", "store", "fs", Some(&back)).unwrap());
        assert!(!crate::session::get_app_dir()
            .unwrap()
            .join("mcp.json")
            .exists());
        assert_eq!(reconcile_agent("claude", &back).unwrap().conflicts.len(), 1);
    }

    #[test]
    #[serial_test::serial]
    fn keep_refuses_a_server_added_back_with_a_malformed_definition() {
        let _home = set_tmp_home();
        reconcile_agent(
            "claude",
            &read(r#"{ "mcpServers": { "fs": { "command": "old" } } }"#),
        )
        .unwrap();
        reconcile_agent("claude", &read(r#"{ "mcpServers": {} }"#)).unwrap();
        let back = NativeRead {
            skipped: vec!["fs".to_string()],
            ..read(r#"{ "mcpServers": {} }"#)
        };

        assert!(!keep_removed("claude", "store", "fs", Some(&back)).unwrap());
        assert!(!crate::session::get_app_dir()
            .unwrap()
            .join("mcp.json")
            .exists());
    }

    #[test]
    #[serial_test::serial]
    fn keep_and_resolve_refuse_a_bundle_owned_name() {
        let _home = set_tmp_home();
        let conflict = make_conflict("claude");
        let fp = conflict.fingerprint();
        let (path, managed) = write_managed_fs();

        let err = resolve_conflict(&conflict, ConflictWinner::Aoe, &fp).unwrap_err();
        assert!(matches!(
            err.downcast_ref::<crate::session::mcp::mcp_overrides::McpWriteError>(),
            Some(crate::session::mcp::mcp_overrides::McpWriteError::ReadOnly(
                _
            ))
        ));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), managed);

        // The refused resolve leaves the conflict open with the same sides.
        let r = reconcile_agent(
            "claude",
            &read(r#"{ "mcpServers": { "fs": { "command": "new" } } }"#),
        )
        .unwrap();
        assert_eq!(r.conflicts.len(), 1);
        assert_eq!(r.conflicts[0].fingerprint(), fp);

        reconcile_agent("claude", &read(r#"{ "mcpServers": {} }"#)).unwrap();
        let err = keep_removed("claude", "store", "fs", None).unwrap_err();
        assert!(matches!(
            err.downcast_ref::<crate::session::mcp::mcp_overrides::McpWriteError>(),
            Some(crate::session::mcp::mcp_overrides::McpWriteError::ReadOnly(
                _
            ))
        ));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), managed);
    }

    #[test]
    #[serial_test::serial]
    fn resolve_conflict_stale_when_native_changes_after_token_captured() {
        let _home = set_tmp_home();
        // Surface sees old->new and captures a token binding both sides.
        let conflict = make_conflict("claude");
        let token = conflict.fingerprint();

        // The native config then changes AGAIN (new -> newer) before the user's
        // resolution lands; the caller reconciles and finds the newer conflict.
        let r = reconcile_agent(
            "claude",
            &read(r#"{ "mcpServers": { "fs": { "command": "newer" } } }"#),
        )
        .unwrap();
        let newer = r.conflicts.into_iter().next().unwrap();

        // Applying the stale token against the newer native definition is
        // rejected, and nothing is promoted to global.
        let status = resolve_conflict(&newer, ConflictWinner::Aoe, &token).unwrap();
        assert_eq!(status, ResolveStatus::Stale);
        let app_dir = crate::session::get_app_dir().unwrap();
        assert!(
            crate::session::mcp::mcp_model::load_global_mcp_servers(&app_dir)
                .unwrap()
                .is_empty()
        );
    }
}
