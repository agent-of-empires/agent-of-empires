//! `get_hidden_env_batch` against a real tmux server.
//!
//! tmux aborts a `;`-separated command list at the first command that fails,
//! so a session whose key is unset truncates every later segment. The batch
//! must not report those sessions as unset.

use agent_of_empires::tmux::test_helpers::{create_session, TmuxTestSession};
use agent_of_empires::tmux::test_support as env;
use serial_test::serial;
use std::process::Command;

fn tmux_available() -> bool {
    Command::new("tmux")
        .arg("-V")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

#[test]
#[serial]
fn batch_reads_sessions_after_one_without_the_key() {
    if !tmux_available() {
        agent_of_empires::test_require::skip_or_fail("tmux not on PATH");
        return;
    }
    crate::common::tmux_socket();
    let names = ["aoe_hb_a", "aoe_hb_b", "aoe_hb_c"];
    let _sessions = names.map(TmuxTestSession::from_name);
    for name in names {
        create_session(name, &["sh"]);
    }
    // The middle session deliberately has no AOE_INSTANCE_ID, like a paired
    // terminal session.
    env::set_hidden_env(names[0], env::AOE_INSTANCE_ID_KEY, "aaa").unwrap();
    env::set_hidden_env(names[2], env::AOE_INSTANCE_ID_KEY, "ccc").unwrap();

    let got = env::get_hidden_env_batch(&names, env::AOE_INSTANCE_ID_KEY);
    let got: Vec<(&str, Option<&str>)> = got
        .iter()
        .map(|(n, v)| (n.as_str(), v.as_deref()))
        .collect();
    assert_eq!(
        got,
        vec![
            ("aoe_hb_a", Some("aaa")),
            ("aoe_hb_b", None),
            ("aoe_hb_c", Some("ccc")),
        ]
    );
}

/// #3616: `show-environment` emits a multiline value as continuation lines, so
/// an unrelated variable can print a line reading `AOE_INSTANCE_ID=...`. The
/// batch must still report the variable's real value.
#[test]
#[serial]
fn batch_ignores_a_multiline_value_that_imitates_the_key() {
    if !tmux_available() {
        agent_of_empires::test_require::skip_or_fail("tmux not on PATH");
        return;
    }
    crate::common::tmux_socket();
    let name = "aoe_hb_multiline";
    create_session(name, &["sh"]);
    let _session = TmuxTestSession::from_name(name);

    env::set_hidden_env(name, env::AOE_INSTANCE_ID_KEY, "real-id").unwrap();
    env::set_hidden_env(
        name,
        "ZZZ",
        &format!("unrelated\n{}=spoofed-id", env::AOE_INSTANCE_ID_KEY),
    )
    .unwrap();

    let got = env::get_hidden_env_batch(&[name], env::AOE_INSTANCE_ID_KEY);
    assert_eq!(got, vec![(name.to_string(), Some("real-id".to_string()))]);
}
