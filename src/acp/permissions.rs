//! Permission UI bridge.

use crate::time::Timestamp;

use super::approvals::{
    is_choice_list, is_destructive, Approval, ApprovalOption, Nonce, ResolvedApproval,
};
use super::state::ToolCall;

/// Build a fresh `Approval` for an incoming permission request.
pub fn build_approval(tool_call: ToolCall, options: Vec<ApprovalOption>) -> Approval {
    build_approval_for_input(tool_call, options, None)
}

/// [`build_approval`] with the call's full arguments, which `args_preview` may have cut.
pub fn build_approval_for_input(
    tool_call: ToolCall,
    options: Vec<ApprovalOption>,
    input: Option<&serde_json::Value>,
) -> Approval {
    let destructive = is_destructive(
        &tool_call.name,
        &tool_call.kind,
        &tool_call.args_preview,
        input,
    );
    Approval {
        nonce: Nonce::new(),
        tool_call,
        destructive,
        choice: is_choice_list(&options),
        options,
        plan: None,
        requested_at: Timestamp::now(),
        resolved: None,
    }
}

/// Mark an approval as resolved with a decision and optional message.
pub fn resolve(
    approval: &mut Approval,
    decision: super::approvals::ApprovalDecision,
    message: Option<String>,
) {
    approval.resolved = Some(ResolvedApproval {
        decision,
        message,
        resolved_at: Timestamp::now(),
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::acp::approvals::ApprovalOptionKind;
    use crate::acp::state::ARGS_CUT_MARKER;
    use serde_json::json;

    fn tool_call(name: &str, kind: &str, args_preview: &str) -> ToolCall {
        ToolCall {
            prompt: None,
            id: "tc".into(),
            name: name.into(),
            kind: kind.into(),
            args_preview: args_preview.into(),
            started_at: Timestamp::now(),
            parent_tool_call_id: None,
            memory_recall: None,
            tool_presentation: None,
            diffs: Vec::new(),
            output_redacted: false,
        }
    }

    #[test]
    fn build_approval_classifies_the_tool_call_and_its_options() {
        let approval = build_approval(
            tool_call("Bash", "execute", r#"{"command":"rm -rf /tmp/x"}"#),
            Vec::new(),
        );
        assert!(!approval.choice);
        assert!(approval.resolved.is_none());
        assert!(!approval.nonce.0.is_empty());

        let options: Vec<_> = ["Alpha", "Bravo"]
            .iter()
            .enumerate()
            .map(|(i, name)| ApprovalOption {
                option_id: format!("choice-{i}"),
                name: (*name).into(),
                kind: ApprovalOptionKind::AllowOnce,
                preview: None,
            })
            .collect();
        let question = build_approval(tool_call("Pi select", "other", "{}"), options.clone());
        assert!(question.choice);
        assert!(!question.destructive);
        assert_eq!(question.options, options);
    }

    #[test]
    fn build_approval_flags_destructive_calls_by_name_or_kind() {
        let commands = [
            "rm -rf ~/work",
            "rm -fr build",
            "git push --force origin main",
            "git push -f origin main",
            "DROP TABLE users",
            "truncate -s 0 app.log",
            "echo x > /dev/sda",
        ]
        .map(|command| (command, json!({ "command": command }).to_string()));
        let cut_write = format!(r#"{{"file_path":"/etc/hosts","content":"127.0{ARGS_CUT_MARKER}"#);

        let mut cases: Vec<(&str, &str, &str, bool)> = commands
            .iter()
            .map(|(command, args)| (*command, "execute", args.as_str(), true))
            .collect();
        #[rustfmt::skip]
        cases.extend([
            // Claude
            ("ls -la", "execute", r#"{"command":"ls -la","description":"List files"}"#, false),
            ("Write /etc/hosts", "edit", r#"{"file_path":"/etc/hosts","content":"x"}"#, true),
            ("Edit /etc/hosts", "edit", r#"{"file_path":"/etc/hosts","old_string":"a","new_string":"b"}"#, true),
            ("Write run.sh", "edit", r##"{"file_path":"/home/me/run.sh","content":"#!/usr/bin/env bash"}"##, false),
            ("Write /usr/bin/tool", "edit", r#"{"file_path":"/usr/bin/tool","content":"x"}"#, true),
            ("Write /System/hosts", "edit", r#"{"file_path":"/System/hosts","content":"x"}"#, true),
            ("Write /private/etc/hosts", "edit", r#"{"file_path":"/private/etc/hosts","content":"x"}"#, true),
            ("Write /home/me/../../etc/hosts", "edit", r#"{"file_path":"/home/me/../../etc/hosts","content":"x"}"#, true),
            ("Write /etc/../home/me/notes", "edit", r#"{"file_path":"/etc/../home/me/notes","content":"x"}"#, false),
            ("Write /home/me/.sshkeys/list", "edit", r#"{"file_path":"/home/me/.sshkeys/list","content":"x"}"#, false),
            ("Write /home/me/.ssh/authorized_keys", "edit", r#"{"file_path":"/home/me/.ssh/authorized_keys","content":"x"}"#, true),
            ("Write src/system/mod.rs", "edit", r#"{"file_path":"/home/me/app/src/system/mod.rs","content":"x"}"#, false),
            ("Edit etc/nginx.conf", "edit", r#"{"file_path":"/home/me/infra/etc/nginx.conf","old_string":"a","new_string":"b"}"#, false),
            ("Write usr/bin/tool", "edit", r#"{"file_path":"/home/me/pkg/usr/bin/tool","content":"x"}"#, false),
            // Codex
            ("rm -rf ~/work", "execute", r#"{"command":"rm -rf ~/work","cwd":"/home/me"}"#, true),
            ("Edit files", "edit", "", false),
            // opencode can send a path relative to the project
            ("write", "edit", r#"{"path":"../../../etc/hosts","content":"x"}"#, true),
            ("write", "edit", r#"{"path":"~/../../etc/hosts","content":"x"}"#, true),
            ("write", "edit", r#"{"path":"etc/nginx.conf","content":"x"}"#, false),
            // Gemini sends no arguments
            ("rm -rf ~/work", "execute", "", true),
            ("Writing to /etc/hosts", "edit", "", true),
            ("Writing to ~/.ssh/config", "edit", "", true),
            ("Writing to .ssh/config", "edit", "", true),
            // tool name alone
            ("Bash", "other", r#"{"command":"rm -rf ~/work"}"#, true),
            ("Terminal", "other", r#"{"command":"rm -rf ~/work"}"#, true),
            ("Bash", "other", r#"{"command":"ls -la"}"#, false),
            ("Write", "other", r#"{"path":"/etc/hosts"}"#, true),
            ("Edit", "other", r#"{"path":"/etc/hosts"}"#, true),
            ("Write", "execute", r#"{"path":"/etc/hosts"}"#, true),
            ("Read", "read", r#"{"path":"/etc/hosts"}"#, false),
            // only the second line of the command is dangerous
            ("Run a command", "execute", r#"{"command":"cd ~\nrm -rf work"}"#, true),
            // no readable path
            ("Edit a file", "edit", &cut_write, true),
            ("Edit a file", "edit", r#"{"target":"/etc/hosts"}"#, true),
            ("Edit a file", "edit", r#"{"file_path":["/etc/hosts"]}"#, true),
            ("Edit a file", "edit", r#"["/etc/hosts"]"#, true),
        ]);

        let wrong: Vec<_> = cases
            .into_iter()
            .filter(|(name, kind, args, expected)| {
                build_approval(tool_call(name, kind, args), Vec::new()).destructive != *expected
            })
            .collect();
        assert!(wrong.is_empty(), "wrong destructive flag: {wrong:#?}");
    }
}
