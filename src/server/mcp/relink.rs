//! Who may take a session as a child: the check a `request_adopt` runs when asked and again when
//! the user accepts, and the lock that keeps two adoptions from closing a cycle.

use rmcp::model::CallToolResult;

use super::control::not_found;
use super::scope::in_tree;
use super::tool_error;
use crate::session::Instance;

/// Held from the ancestry check to the write of an adoption, so two adoptions that each look
/// acyclic cannot together close a cycle.
pub(crate) static PARENT_CHANGES: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn live(inst: &Instance) -> bool {
    !inst.is_trashed() && !inst.is_archived()
}

fn refusal(code: &str, message: impl Into<String>) -> Box<CallToolResult> {
    Box::new(tool_error(code, message))
}

/// Whether `caller` may take `target` as a child: `Ok(false)` when it already is one.
pub(crate) fn check_adopt(
    instances: &[Instance],
    caller: &str,
    target: &str,
) -> Result<bool, Box<CallToolResult>> {
    let me = instances
        .iter()
        .find(|i| i.id == caller && live(i))
        .ok_or_else(|| Box::new(not_found(caller)))?;
    let session = instances
        .iter()
        .find(|i| i.id == target && live(i))
        .ok_or_else(|| Box::new(not_found(target)))?;
    if target == caller {
        return Err(refusal("invalid_request", "A session cannot adopt itself."));
    }
    if session.source_profile != me.source_profile {
        return Err(refusal(
            "invalid_request",
            "The session is in another profile than the adopting one.",
        ));
    }
    match session.parent_session_id.as_deref() {
        Some(parent) if parent == caller => return Ok(false),
        Some(_) => return Err(refusal("already_managed", "Another session manages it.")),
        None => {}
    }
    if in_tree(instances, target, caller) {
        return Err(refusal(
            "invalid_request",
            "The session is the adopting one's own manager or an ancestor of it.",
        ));
    }
    if me.is_sandboxed() && !session.is_sandboxed() {
        return Err(refusal(
            "out_of_scope",
            "A sandboxed session takes only sandboxed children.",
        ));
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(id: &str, parent: Option<&str>) -> Instance {
        let mut inst = Instance::new(id, "/repo");
        inst.id = id.to_string();
        inst.parent_session_id = parent.map(str::to_string);
        inst.source_profile = "work".into();
        inst
    }

    fn code(result: Result<bool, Box<CallToolResult>>) -> String {
        match result {
            Ok(changed) => format!("ok:{changed}"),
            Err(e) => e.structured_content.unwrap()["code"]
                .as_str()
                .unwrap()
                .to_string(),
        }
    }

    #[test]
    fn adopt_takes_only_a_free_top_level_live_session_of_the_same_profile() {
        let mut trashed = session("trashed", None);
        trashed.trash();
        let mut elsewhere = session("elsewhere", None);
        elsewhere.source_profile = "other".into();
        let mut boxed = session("boxed", None);
        boxed.sandbox_info = Some(
            serde_json::from_value(
                serde_json::json!({"enabled": true, "image": "img", "container_name": "boxed"}),
            )
            .unwrap(),
        );
        let fleet = [
            session("boss", None),
            session("me", Some("boss")),
            session("free", None),
            session("mine", Some("boss")),
            session("theirs", Some("other-boss")),
            session("manager", None),
            session("managed", Some("manager")),
            trashed,
            elsewhere,
            boxed,
        ];
        for (caller, target, expected) in [
            ("boss", "free", "ok:true"),
            ("boss", "mine", "ok:false"),
            ("boss", "theirs", "already_managed"),
            ("boss", "manager", "ok:true"),
            ("me", "boss", "invalid_request"),
            ("boss", "boss", "invalid_request"),
            ("boss", "trashed", "not_found"),
            ("boss", "missing", "not_found"),
            ("boss", "elsewhere", "invalid_request"),
            ("me", "free", "ok:true"),
        ] {
            assert_eq!(
                code(check_adopt(&fleet, caller, target)),
                expected,
                "{caller} adopts {target}"
            );
        }

        let mut sandboxed_caller = session("boxed-boss", None);
        sandboxed_caller.sandbox_info = fleet[9].sandbox_info.clone();
        let with_caller = [sandboxed_caller, session("free", None), fleet[9].clone()];
        assert_eq!(
            code(check_adopt(&with_caller, "boxed-boss", "free")),
            "out_of_scope"
        );
        assert_eq!(
            code(check_adopt(&with_caller, "boxed-boss", "boxed")),
            "ok:true"
        );
    }
}
