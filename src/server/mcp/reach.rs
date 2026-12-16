//! What a scoped `/mcp` caller may touch, by its `mcp.access` level.
//!
//! The level resolves per request from the caller's session row, its project, its profile and
//! the global setting, so an edit applies at once. The sandbox caps it at `tree`.

use std::path::Path;

use crate::session::config::McpAccess;
use crate::session::Instance;

use super::scope::in_tree;
use super::McpServer;

/// The effective level for a session with `own`, in a project with `project`, under `config`.
/// The first layer that is not `inherit` wins, and a sandboxed session never exceeds `tree`.
pub(super) fn resolve_access(
    own: McpAccess,
    project: McpAccess,
    config: McpAccess,
    sandboxed: bool,
) -> McpAccess {
    let level = [own, project, config]
        .into_iter()
        .find(|level| !level.is_inherit())
        .unwrap_or(McpAccess::Tree);
    if sandboxed {
        level.min(McpAccess::Tree)
    } else {
        level
    }
}

/// A scoped caller's identity and level for one request.
#[derive(Debug, Clone)]
pub(super) struct Reach {
    pub caller: String,
    pub level: McpAccess,
    pub sandboxed: bool,
    pub profile: String,
    /// The level could not be resolved from the registry or the configuration.
    pub unresolved: bool,
}

fn live(inst: &Instance) -> bool {
    !inst.is_trashed() && !inst.is_archived()
}

/// Another live session started by the caller's parent.
fn is_sibling(instances: &[Instance], caller: &str, id: &str) -> bool {
    let Some(caller) = instances.iter().find(|i| i.id == caller) else {
        return false;
    };
    let Some(parent) = caller.parent_session_id.as_deref() else {
        return false;
    };
    instances.iter().any(|i| {
        i.id == id
            && i.id != caller.id
            && i.parent_session_id.as_deref() == Some(parent)
            && i.source_profile == caller.source_profile
            && live(i)
    })
}

/// A live session the user linked to the caller, held by both sides.
pub(super) fn is_linked(instances: &[Instance], caller: &str, id: &str) -> bool {
    let (Some(me), Some(other)) = (
        instances.iter().find(|i| i.id == caller),
        instances.iter().find(|i| i.id == id),
    ) else {
        return false;
    };
    id != caller
        && live(other)
        && !other.is_sandboxed()
        && me.source_profile == other.source_profile
        && me.mcp_links.iter().any(|l| l == id)
        && other.mcp_links.iter().any(|l| l == caller)
}

impl Reach {
    /// A caller whose session is gone, trashed or archived, or whose level could not be read, has
    /// no authority.
    pub(super) fn present(&self, instances: &[Instance]) -> bool {
        !self.unresolved && instances.iter().any(|i| i.id == self.caller && live(i))
    }

    /// Whether the caller may send to, read or wait on `id`.
    pub(super) fn reaches(&self, instances: &[Instance], id: &str) -> bool {
        if !self.present(instances) {
            return false;
        }
        let Some(target) = instances.iter().find(|i| i.id == id) else {
            return false;
        };
        match self.level {
            McpAccess::Full => true,
            McpAccess::Profile => live(target) && target.source_profile == self.profile,
            _ => {
                in_tree(instances, &self.caller, id)
                    || (!self.sandboxed
                        && (is_sibling(instances, &self.caller, id)
                            || is_linked(instances, &self.caller, id)))
            }
        }
    }

    /// Whether the caller may set `id`'s level: its reach without links, which grant messages only.
    pub(super) fn governs(&self, instances: &[Instance], id: &str) -> bool {
        self.reaches(instances, id)
            && (matches!(self.level, McpAccess::Full | McpAccess::Profile)
                || in_tree(instances, &self.caller, id)
                || (!self.sandboxed && is_sibling(instances, &self.caller, id)))
    }

    /// Whether the caller may list the approvals of, or answer them for, `id`: never itself
    /// and never a session it descends from. Beyond that tree it is no boundary: a peer can answer.
    pub(super) fn administers(&self, instances: &[Instance], id: &str) -> bool {
        id != self.caller
            && self.present(instances)
            && !in_tree(instances, id, &self.caller)
            && match self.level {
                McpAccess::Full | McpAccess::Profile => self.reaches(instances, id),
                _ => in_tree(instances, &self.caller, id),
            }
    }

    /// Whether the caller may parent a new session on `id`.
    pub(super) fn may_parent(&self, instances: &[Instance], id: &str) -> bool {
        if !self.present(instances) {
            return false;
        }
        match self.level {
            McpAccess::Full | McpAccess::Profile => self.reaches(instances, id),
            _ => in_tree(instances, &self.caller, id),
        }
    }
}

impl McpServer {
    /// The caller's identity and effective level, read from the live state and configuration.
    pub(super) async fn reach_of(&self, caller: &str) -> Reach {
        let (own, sandboxed, profile, repo) = {
            let instances = self.state.instances.read().await;
            match instances.iter().find(|i| i.id == caller) {
                Some(i) => (
                    i.mcp_access,
                    i.is_sandboxed(),
                    i.source_profile.clone(),
                    i.repo_path().to_string(),
                ),
                None => (McpAccess::Inherit, true, String::new(), String::new()),
            }
        };
        let caller_profile = profile.clone();
        let resolved = tokio::task::spawn_blocking(move || {
            let project =
                crate::session::projects::find_by_canonical_path_strict(&profile, Path::new(&repo))
                    .ok()
                    .map(|found| found.map_or(McpAccess::Inherit, |p| p.overrides.mcp_access));
            let config = crate::session::config::profile_config::mcp_access_for(&profile);
            project.zip(config)
        })
        .await
        .ok()
        .flatten();
        let unresolved = resolved.is_none();
        let (project, config) = resolved.unwrap_or((McpAccess::Inherit, McpAccess::Inherit));
        Reach {
            caller: caller.to_string(),
            level: if unresolved {
                McpAccess::Tree
            } else {
                resolve_access(own, project, config, sandboxed)
            },
            sandboxed,
            profile: caller_profile,
            unresolved,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(id: &str, parent: Option<&str>, profile: &str) -> Instance {
        let mut inst = Instance::new(id, "/repo");
        inst.id = id.to_string();
        inst.parent_session_id = parent.map(str::to_string);
        inst.source_profile = profile.to_string();
        inst
    }

    #[test]
    fn the_first_layer_that_is_not_inherit_wins() {
        use McpAccess::*;
        for (own, project, config, sandboxed, expected) in [
            (Inherit, Inherit, Inherit, false, Tree),
            (Inherit, Inherit, Profile, false, Profile),
            (Inherit, Full, Profile, false, Full),
            (Tree, Full, Full, false, Tree),
            (Profile, Tree, Full, false, Profile),
            (Full, Full, Full, true, Tree),
            (Profile, Inherit, Inherit, true, Tree),
        ] {
            assert_eq!(
                resolve_access(own, project, config, sandboxed),
                expected,
                "{own:?} {project:?} {config:?} sandboxed={sandboxed}"
            );
        }
    }

    fn fleet() -> Vec<Instance> {
        let mut trashed = session("trashed", Some("boss"), "work");
        trashed.trash();
        vec![
            session("boss", None, "work"),
            session("me", Some("boss"), "work"),
            session("sibling", Some("boss"), "work"),
            session("child", Some("me"), "work"),
            session("grandchild", Some("child"), "work"),
            session("stranger", None, "work"),
            session("elsewhere", None, "other"),
            session("foreign-sibling", Some("boss"), "other"),
            trashed,
        ]
    }

    fn reach(level: McpAccess, sandboxed: bool) -> Reach {
        Reach {
            caller: "me".into(),
            level,
            sandboxed,
            profile: "work".into(),
            unresolved: false,
        }
    }

    #[test]
    fn each_level_reaches_what_it_names() {
        let all = fleet();
        // (target, tree, sandboxed tree, profile, full)
        for (id, tree, boxed, profile, full) in [
            ("me", true, true, true, true),
            ("child", true, true, true, true),
            ("grandchild", true, true, true, true),
            ("sibling", true, false, true, true),
            ("boss", false, false, true, true),
            ("stranger", false, false, true, true),
            ("foreign-sibling", false, false, false, true),
            ("elsewhere", false, false, false, true),
            ("trashed", false, false, false, true),
            ("missing", false, false, false, false),
        ] {
            assert_eq!(
                reach(McpAccess::Tree, false).reaches(&all, id),
                tree,
                "tree {id}"
            );
            assert_eq!(
                reach(McpAccess::Tree, true).reaches(&all, id),
                boxed,
                "boxed {id}"
            );
            assert_eq!(
                reach(McpAccess::Profile, false).reaches(&all, id),
                profile,
                "profile {id}"
            );
            assert_eq!(
                reach(McpAccess::Full, false).reaches(&all, id),
                full,
                "full {id}"
            );
        }
    }

    #[test]
    fn a_grandchild_cannot_reach_up_but_reaches_its_siblings() {
        let mut all = fleet();
        all.push(session("cousin", Some("child"), "work"));
        let grandchild = Reach {
            caller: "grandchild".into(),
            level: McpAccess::Tree,
            sandboxed: false,
            profile: "work".into(),
            unresolved: false,
        };
        assert!(!grandchild.reaches(&all, "child"));
        assert!(!grandchild.reaches(&all, "me"));
        assert!(grandchild.reaches(&all, "cousin"));
    }

    #[test]
    fn a_link_reaches_at_tree_only_while_both_sides_hold_it() {
        let mut all = fleet();
        let set = |all: &mut Vec<Instance>, id: &str, links: &[&str]| {
            all.iter_mut().find(|i| i.id == id).unwrap().mcp_links =
                links.iter().map(|l| l.to_string()).collect();
        };
        set(&mut all, "me", &["stranger", "elsewhere", "trashed"]);
        assert!(!reach(McpAccess::Tree, false).reaches(&all, "stranger"));
        set(&mut all, "stranger", &["me"]);
        set(&mut all, "elsewhere", &["me"]);
        set(&mut all, "trashed", &["me"]);
        assert!(reach(McpAccess::Tree, false).reaches(&all, "stranger"));
        assert!(
            !reach(McpAccess::Tree, true).reaches(&all, "stranger"),
            "a sandboxed session is never widened by a link"
        );
        assert!(!reach(McpAccess::Tree, false).reaches(&all, "elsewhere"));
        assert!(!reach(McpAccess::Tree, false).reaches(&all, "trashed"));
        assert!(
            !reach(McpAccess::Tree, false).administers(&all, "stranger"),
            "a link is no authority over approvals"
        );
        assert!(!reach(McpAccess::Tree, false).may_parent(&all, "stranger"));
    }

    #[test]
    fn approvals_go_down_the_tree_and_never_to_the_caller() {
        let all = fleet();
        for (level, id, expected) in [
            (McpAccess::Tree, "child", true),
            (McpAccess::Tree, "grandchild", true),
            (McpAccess::Tree, "sibling", false),
            (McpAccess::Tree, "boss", false),
            (McpAccess::Tree, "me", false),
            (McpAccess::Profile, "sibling", true),
            (McpAccess::Profile, "boss", false),
            (McpAccess::Profile, "stranger", true),
            (McpAccess::Profile, "elsewhere", false),
            (McpAccess::Profile, "me", false),
            (McpAccess::Full, "boss", false),
            (McpAccess::Full, "elsewhere", true),
            (McpAccess::Full, "me", false),
        ] {
            assert_eq!(
                reach(level, false).administers(&all, id),
                expected,
                "{level:?} {id}"
            );
        }
    }

    #[test]
    fn a_trashed_or_unresolved_caller_has_no_authority() {
        let all = fleet();
        let trashed = Reach {
            caller: "trashed".into(),
            level: McpAccess::Full,
            sandboxed: false,
            profile: "work".into(),
            unresolved: false,
        };
        let unresolved = Reach {
            unresolved: true,
            ..reach(McpAccess::Full, false)
        };
        for caller in [trashed, unresolved] {
            assert!(!caller.reaches(&all, "child"));
            assert!(!caller.administers(&all, "child"));
            assert!(!caller.may_parent(&all, "child"));
        }
    }

    #[test]
    fn a_parent_must_be_inside_the_levels_reach() {
        let all = fleet();
        assert!(reach(McpAccess::Tree, false).may_parent(&all, "me"));
        assert!(reach(McpAccess::Tree, false).may_parent(&all, "grandchild"));
        assert!(!reach(McpAccess::Tree, false).may_parent(&all, "sibling"));
        assert!(reach(McpAccess::Profile, false).may_parent(&all, "stranger"));
        assert!(!reach(McpAccess::Profile, false).may_parent(&all, "elsewhere"));
        assert!(reach(McpAccess::Full, false).may_parent(&all, "elsewhere"));
    }
}
