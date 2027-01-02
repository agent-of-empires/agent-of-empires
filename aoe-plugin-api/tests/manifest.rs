use aoe_plugin_api::{
    lucide_icon_name_ok, screenshot_path_ok, ManifestError, PluginManifest, RuntimeSpec,
    SettingType, UiSlot,
};

fn manifest(api_version: u32, body: &str) -> String {
    format!(
        "id = \"acme.thing\"\nname = \"Thing\"\nversion = \"0.1.0\"\napi_version = {api_version}\n{body}"
    )
}

fn parse(api_version: u32, body: &str) -> PluginManifest {
    PluginManifest::from_toml_str(&manifest(api_version, body))
        .unwrap_or_else(|e| panic!("manifest should parse: {e}\n{body}"))
}

fn invalid(api_version: u32, body: &str) -> Vec<String> {
    match PluginManifest::from_toml_str(&manifest(api_version, body)) {
        Err(ManifestError::Invalid(m)) => m,
        other => panic!("expected Invalid for {body:?}, got {other:?}"),
    }
}

#[test]
fn agent_contract_rejects_unsafe_or_unsupported_declarations() {
    let valid = r#"
capabilities = ["session.integration"]
[[agent_integrations]]
tool = "example"
command = "example"
provider_versions = ["^1"]
[agent_integrations.launch]
oneshot_flag = "-p"
instruction_flag = "--instruction {}"
[agent_integrations.launch.container_env]
EXAMPLE_HOME = "/state"
[agent_integrations.launch.resume]
kind = "flag"
flag = "--resume"
[agent_integrations.launch.capture]
backend = "omp"
host = "pane_scoped"
sandbox = "pane_scoped"
[agent_integrations.detection]
mode = "native_only"
[agent_integrations.reply_fallback]
allow = [{ kind = "named", value = "Enter" }]
deny = [{ kind = "literal", value = "n" }]
"#;
    let check = |body: &str| {
        let parsed: PluginManifest = toml::from_str(&manifest(21, body)).unwrap();
        match parsed.validate() {
            Err(ManifestError::Invalid(errors)) => errors,
            result => panic!("expected invalid declaration: {result:?}"),
        }
    };
    parse(21, valid);
    for body in [
        valid.replace("host = \"pane_scoped\"", "host = \"unsupported\""),
        valid.replace("sandbox = \"pane_scoped\"", "sandbox = \"unsupported\""),
    ] {
        parse(21, &body);
    }
    for (body, expected) in [
        (
            valid.replace("--instruction {}", "--instruction '{}'"),
            "instruction_flag",
        ),
        (
            valid.replace("--instruction {}", "--instruction {}suffix"),
            "instruction_flag",
        ),
        (
            valid.replace("oneshot_flag = \"-p\"", "oneshot_flag = \"-p\u{202e}\""),
            "oneshot_flag",
        ),
        (
            valid.replace("--instruction {}", "--instruction\u{200b} {}"),
            "instruction_flag",
        ),
        (
            valid.replace("flag = \"--resume\"", "flag = \"--resume\u{200b}\""),
            "launch.resume",
        ),
        (
            valid.replace("value = \"n\"", "value = \"n\u{202e}\""),
            "invalid key",
        ),
        (valid.replace("EXAMPLE_HOME", "HOME"), "container_env"),
        (
            valid.replace(
                "[agent_integrations.launch.capture]\nbackend = \"omp\"\nhost = \"pane_scoped\"\nsandbox = \"pane_scoped\"\n",
                "",
            ),
            "resume requires pane-scoped capture",
        ),
        (
            valid.replace(
                "host = \"pane_scoped\"\nsandbox = \"pane_scoped\"",
                "host = \"unsupported\"\nsandbox = \"unsupported\"",
            ),
            "resume requires pane-scoped capture",
        ),
        (
            valid.replace("backend = \"omp\"", "backend = \"codex\""),
            "capture combination",
        ),
        (
            valid.replace(
                "sandbox = \"pane_scoped\"",
                "sandbox = \"managed_exclusive_store\"",
            ),
            "capture combination",
        ),
        (
            valid.replace("value = \"Enter\"", "value = \"F01\""),
            "invalid key",
        ),
    ] {
        let errors = check(&body);
        assert!(
            errors.iter().any(|error| error.contains(expected)),
            "{expected}: {errors:?}"
        );
    }
}

#[test]
fn store_needs_api_68_a_safe_variable_and_a_home_relative_pinned_dir() {
    let body = |var: &str, dir: &str, pin: bool| {
        format!(
            "[[agent_integrations]]\ntool = \"example\"\ncommand = \"example\"\n\
             [agent_integrations.store]\nconfig_dir_env = \"{var}\"\ndefault_dir = \"{dir}\"\n\
             pin_per_conversation = {pin}\n"
        )
    };
    let ok = body("EXAMPLE_HOME", ".example", true);
    assert!(parse(68, &ok).agent_integrations[0].store.is_some());
    // A released API keeps its rules: the host refuses this own-tool store, not the manifest.
    let released = body("NODE_OPTIONS", ".example", true);
    for api in [68, 75] {
        assert!(parse(api, &released).agent_integrations[0].store.is_some());
    }
    for (api, text, expected) in [
        (67, ok.clone(), "store requires api_version >= 68"),
        (
            68,
            body("EXAMPLE_TOKEN", ".example", true),
            "store.config_dir_env",
        ),
        (
            76,
            body("NODE_OPTIONS", ".example", true),
            "store.config_dir_env",
        ),
        (
            76,
            body("AOE_HOME", ".example", true),
            "store.config_dir_env",
        ),
        (
            76,
            ok.replace(
                "[agent_integrations.store]",
                "[agent_integrations.launch.container_env]\nEXAMPLE_HOME = \"relative\"\n\
                 [agent_integrations.store]",
            ),
            "launch.container_env value",
        ),
        (
            76,
            format!(
                "{ok}[agent_integrations.acp]\nid = \"example\"\ndisplay_name = \"Example\"\n\
                 failure_policy = \"refuse\"\n[agent_integrations.acp.proxy]\n\
                 command = \"bin/proxy\"\nprotocol_version = 2\nprimitive_schema_version = 3\n\
                 [agent_integrations.acp.env.defaults]\nEXAMPLE_HOME = \"/other\"\n"
            ),
            "acp.env.defaults key",
        ),
        (
            76,
            ok.replace(
                "[agent_integrations.store]",
                "[agent_integrations.launch.yolo]\nkind = \"env\"\nkey = \"EXAMPLE_HOME\"\n\
                 value = \"1\"\n[agent_integrations.store]",
            ),
            "launch.yolo variable",
        ),
        (68, body("EXAMPLE_HOME", "/abs", true), "store.default_dir"),
        (
            76,
            ok.replace(
                "[agent_integrations.store]",
                "[agent_integrations.hooks]\nsettings_rel_path = \".config/example/hooks.json\"\n\
                 config_dir_env_var = \"EXAMPLE_HOME\"\nformat = \"json_settings\"\n\
                 [[agent_integrations.hooks.events]]\nevent = \"Stop\"\nstatus = \"idle\"\n\
                 [agent_integrations.store]",
            ),
            "directory of hooks.settings_rel_path",
        ),
        (
            68,
            body("EXAMPLE_HOME", "../out", true),
            "store.default_dir",
        ),
        (
            68,
            body("EXAMPLE_HOME", ".example", false),
            "store.pin_per_conversation",
        ),
    ] {
        let errors = invalid(api, &text);
        assert!(
            errors.iter().any(|e| e.contains(expected)),
            "{expected}: {errors:?}"
        );
    }
    for (legacy, current, refused) in [
        ("EXAMPLE_HOME", "OTHER_HOME", true),
        ("OTHER_HOME", "EXAMPLE_HOME", true),
        ("OTHER_HOME", "OTHER_HOME", false),
    ] {
        let text = ok.replace(
            "[agent_integrations.store]",
            &format!(
                "[agent_integrations.launch.yolo]\nkind = \"either_generation\"\n\
                 [agent_integrations.launch.yolo.legacy]\nkind = \"env\"\nkey = \"{legacy}\"\nvalue = \"1\"\n\
                 [agent_integrations.launch.yolo.current]\nkind = \"env\"\nkey = \"{current}\"\nvalue = \"1\"\n\
                 [agent_integrations.store]"
            ),
        );
        if refused {
            let errors = invalid(76, &text);
            assert!(
                errors.iter().any(|e| e.contains("launch.yolo variable")),
                "{errors:?}"
            );
        } else {
            parse(76, &text);
        }
    }
}

#[test]
fn api_76_rejects_a_store_assignment_in_the_terminal_command_prefix() {
    let body = |command: &str| {
        format!(
            "[[agent_integrations]]\ntool = \"example\"\ncommand = \"{command}\"\n\
             [agent_integrations.store]\nconfig_dir_env = \"EXAMPLE_HOME\"\n\
             default_dir = \".example\"\n"
        )
    };
    for command in [
        "EXAMPLE_HOME=./command-store example",
        "OTHER_HOME=/ordinary EXAMPLE_HOME= example",
    ] {
        let manifest = body(command);
        assert_eq!(
            parse(75, &manifest).agent_integrations[0]
                .command
                .as_deref(),
            Some(command)
        );
        let errors = invalid(76, &manifest);
        assert!(
            errors.iter().any(|error| error.contains(
                "command must not assign store.config_dir_env (EXAMPLE_HOME) in the Terminal command prefix"
            )),
            "{errors:?}"
        );
    }
    let control = "OTHER_HOME=/ordinary example EXAMPLE_HOME=argument";
    assert_eq!(
        parse(76, &body(control)).agent_integrations[0]
            .command
            .as_deref(),
        Some(control)
    );
}

#[test]
fn store_transcript_needs_api_75_and_one_shape() {
    let body = |transcript: &str| {
        format!(
            "[[agent_integrations]]\ntool = \"example\"\ncommand = \"example\"\n\
             [agent_integrations.store]\nconfig_dir_env = \"EXAMPLE_HOME\"\n\
             default_dir = \".example\"\ntranscript = \"{transcript}\"\n"
        )
    };
    let parsed = parse(75, &body("a/b/{cwd}/{id}.jsonl"));
    let store = parsed.agent_integrations[0].store.as_ref().unwrap();
    let layout = store.transcript_layout().unwrap();
    assert_eq!((layout.directory, layout.suffix), ("a/b", ".jsonl"));
    let errors = invalid(74, &body("projects/{cwd}/{id}.jsonl"));
    let want = "store.transcript requires api_version >= 75";
    assert!(errors.iter().any(|e| e.contains(want)), "{errors:?}");
    for transcript in [
        "{cwd}/{id}.jsonl",
        "projects/{id}.jsonl",
        "projects/{cwd}/{id}",
        "projects/{cwd}/{id}.a/b",
        "projects/{cwd}/{id}.{cwd}",
        "../projects/{cwd}/{id}.jsonl",
        "{cwd}/x/{cwd}/{id}.jsonl",
    ] {
        let errors = invalid(75, &body(transcript));
        assert!(
            errors
                .iter()
                .any(|e| e.contains("store.transcript must be")),
            "{transcript}: {errors:?}"
        );
    }
}

#[test]
fn startup_turns_need_api_75_and_disjoint_option_lists() {
    let body = |tables: &str| {
        format!(
            "[[agent_integrations]]\ntool = \"example\"\ncommand = \"example\"\n\
             [agent_integrations.launch.startup_turns]\n{tables}\n"
        )
    };
    let valid = "value_options = [\"--model\"]\noptional_value_options = [\"--resume\"]\nswitches = [\"--yolo\"]";
    let manifest = parse(75, &body(valid));
    let turns = manifest.agent_integrations[0]
        .launch
        .as_ref()
        .unwrap()
        .startup_turns
        .as_ref()
        .unwrap();
    assert_eq!(turns.value_options, ["--model"]);
    assert_eq!(turns.optional_value_options, ["--resume"]);
    assert_eq!(turns.switches, ["--yolo"]);
    let overlap = "value_options = [\"--model\"]\nswitches = [\"--model\"]";
    for (api, tables, expected) in [
        (74, valid, "launch.startup_turns requires api_version >= 75"),
        (75, overlap, "declares an option in more than one list"),
        (
            75,
            "switches = [\"--bad option\"]",
            "startup_turns.switches",
        ),
    ] {
        let errors = invalid(api, &body(tables));
        assert!(
            errors.iter().any(|e| e.contains(expected)),
            "{expected}: {errors:?}"
        );
    }
}

#[test]
fn preassign_capture_needs_api_62_flag_pair_and_extension_sidecar() {
    let body = |resume: &str, backend: &str| {
        format!(
            r#"
[[agent_integrations]]
tool = "example"
command = "example"
[agent_integrations.launch.resume]
{resume}
[agent_integrations.launch.capture]
backend = "{backend}"
host = "pane_scoped"
sandbox = "unsupported"
preassign = true
"#
        )
    };
    let pair = "kind = \"flag_pair\"\nexisting = \"--resume\"\nnew_session = \"--session-id\"";
    let ok = body(pair, "extension_sidecar");
    parse(62, &ok);
    for (api, text, expected) in [
        (61, ok.clone(), "preassign requires api_version >= 62"),
        (
            62,
            body("kind = \"flag\"\nflag = \"--resume\"", "extension_sidecar"),
            "preassign requires resume kind = \"flag_pair\"",
        ),
        (
            62,
            body(pair, "omp"),
            "launch.capture.preassign requires backend = \"extension_sidecar\"",
        ),
    ] {
        let errors = invalid(api, &text);
        assert!(
            errors.iter().any(|e| e.contains(expected)),
            "{expected}: {errors:?}"
        );
    }
}

#[test]
fn agent_integrations_require_api_capability_and_unique_valid_tools() {
    let base = r#"
id = "acme.session-agent"
name = "Session Agent"
version = "0.1.0"
api_version = {api_version}
capabilities = {capabilities}
[[agent_integrations]]
tool = "session-agent"
provider_versions = ["=1.2.3"]
command = "session-agent --"
replies = true
"#;
    let valid = base
        .replace("{api_version}", "19")
        .replace("{capabilities}", r#"["session.integration"]"#);
    let parsed = PluginManifest::from_toml_str(&valid).expect("valid integration parses");
    assert_eq!(
        parsed.agent_integrations[0].command.as_deref(),
        Some("session-agent --")
    );
    assert_eq!(parsed.agent_integrations[0].tool, "session-agent");
    let launch_only = base
        .replace("{api_version}", "19")
        .replace("{capabilities}", "[]")
        .replace("provider_versions = [\"=1.2.3\"]\n", "")
        .replace("replies = true\n", "replies = false\n");
    let parsed_launch_only =
        PluginManifest::from_toml_str(&launch_only).expect("launch-only agent parses");
    assert!(parsed_launch_only.agent_integrations[0]
        .provider_versions
        .is_empty());
    for version in ["1.2.2", "1.2.4", "1.2.3-rc.1", "2.0.0", "unknown"] {
        assert!(parsed.agent_integrations[0]
            .provider_compat(version)
            .is_err());
    }
    assert!(parsed.agent_integrations[0]
        .provider_compat("1.2.3")
        .is_ok());
    for ranges in ["[]", r#"["not semver"]"#, r#"[""]"#] {
        let invalid = valid.replace(r#"["=1.2.3"]"#, ranges);
        assert!(matches!(
            PluginManifest::from_toml_str(&invalid),
            Err(ManifestError::Invalid(_))
        ));
    }

    let cases = [
        (
            base.replace("{api_version}", "18")
                .replace("{capabilities}", r#"["session.integration"]"#),
            "require api_version >= 19",
        ),
        (
            base.replace("{api_version}", "19")
                .replace("{capabilities}", "[]"),
            "require the session.integration capability",
        ),
        (
            base.replace("{api_version}", "19")
                .replace("{capabilities}", r#"["session.integration"]"#)
                .replace("tool = \"session-agent\"", "tool = \"Session-Agent\""),
            "lowercase agent id",
        ),
        (
            format!("{valid}\n[[agent_integrations]]\ntool = \"session-agent\"\nprovider_versions = [\"=1.2.3\"]\n"),
            "must not repeat tool",
        ),
        (
            base.replace("{api_version}", "19")
                .replace("{capabilities}", r#"["session.integration"]"#)
                .replace("tool = \"session-agent\"", "tool = \"\""),
            "must be a nonempty lowercase agent id",
        ),
        (
            launch_only.replace("replies = false", "replies = true"),
            "require the session.integration capability",
        ),
        (
            base.replace("{api_version}", "18")
                .replace("{capabilities}", r#"["session.integration"]"#)
                .replace(
                    "\n[[agent_integrations]]\ntool = \"session-agent\"\nprovider_versions = [\"=1.2.3\"]\ncommand = \"session-agent --\"\nreplies = true\n",
                    "\n",
                ),
            "session.integration capability requires api_version >= 19",
        ),
    ];
    for (toml, expected_error) in cases {
        let error = PluginManifest::from_toml_str(&toml).unwrap_err();
        assert!(
            matches!(&error, ManifestError::Invalid(errors) if errors.iter().any(|item| item.contains(expected_error))),
            "expected {expected_error:?}, got {error:?}"
        );
    }
}

#[test]
fn agent_launch_env_accepts_only_declared_template_variables() {
    let manifest = |env: &str| {
        format!(
            "[[agent_integrations]]\ntool = \"session-agent\"\ncommand = \"session-agent\"\n\
             [agent_integrations.launch.env]\n{env}"
        )
    };
    for env in [
        "STORE = \"{instance_dir}/store\"\n",
        "CWD = \"{cwd}\"\nHOME_DIR = \"{home}/store\"\nLAUNCH = \"{launch_id}\"\nID = \"{instance_id}\"\n",
        "PLAIN = \"literal\"\n",
    ] {
        let parsed = parse(54, &manifest(env));
        assert!(!parsed.agent_integrations[0]
            .launch
            .as_ref()
            .unwrap()
            .env
            .is_empty());
    }
    for env in [
        // A name outside the closed set, and a brace that never closes.
        "STORE = \"{store}\"\n",
        "STORE = \"{instance_dir\"\n",
        "STORE = \"{}\"\n",
        // Names the host owns.
        "PATH = \"{home}/bin\"\n",
        "PWD = \"{cwd}\"\n",
        "AOE_STORE = \"{instance_dir}\"\n",
    ] {
        let errors = invalid(54, &manifest(env));
        assert!(
            errors.iter().any(|error| error.contains("launch.env")),
            "{env:?}: {errors:?}"
        );
    }
    // launch.env would move the directory the host's hook writers resolve.
    let errors = invalid(
        54,
        &agent(&format!(
            "{HOOKS}[agent_integrations.launch.env]\nEXAMPLE_CONFIG_DIR = \"{{home}}/x\"\n"
        )),
    );
    assert!(
        errors
            .iter()
            .any(|e| e.contains("must not also be a launch.env key")),
        "{errors:?}"
    );
    let errors = invalid(
        54,
        &manifest(
            "EXT_DIR = \"{home}/x\"\n[agent_integrations.extension]\nconfig_dir = \".agent\"\n\
             config_dir_env_var = \"EXT_DIR\"\n\
             [[agent_integrations.extension.files]]\nsource = \"a.js\"\ntarget = \"a.js\"\n",
        ),
    );
    assert!(
        errors
            .iter()
            .any(|e| e.contains("extension.config_dir_env_var must not also be a launch.env key")),
        "{errors:?}"
    );
    // A host older than 54 never applies the map, so a nonempty one needs 54.
    let errors = invalid(53, &manifest("STORE = \"{cwd}\"\n"));
    assert!(
        errors
            .iter()
            .any(|e| e.contains("launch.env requires api_version >= 54")),
        "{errors:?}"
    );

    // A rejected name comes from the manifest unchecked, and the diagnostic
    // reaches install errors and the consent preview, so it is escaped rather
    // than printed raw.
    for env in [
        "STORE = \"{store\\u202e}\"\n",
        "STORE = \"{\\u001b}]8;;http://example.invalid\\u0007}\"\n",
    ] {
        let errors = invalid(54, &manifest(env));
        let joined = errors.join("\n");
        assert!(joined.contains("launch.env"), "{env:?}: {joined}");
        assert!(
            !joined
                .chars()
                .any(|c| c.is_control() || matches!(c, '\u{202e}' | '\u{202c}')),
            "{env:?}: {joined}"
        );
    }
}

#[test]
fn an_extension_declares_relative_files_and_only_from_api_46() {
    let manifest = |extension: &str| {
        format!(
            "[[agent_integrations]]\ntool = \"session-agent\"\ncommand = \"session-agent\"\n{extension}"
        )
    };
    let file = |source: &str, target: &str| {
        format!(
            "[[agent_integrations.extension.files]]\nsource = \"{source}\"\ntarget = \"{target}\"\n"
        )
    };
    let declared = |config_dir: &str, files: &str| {
        format!("[agent_integrations.extension]\nconfig_dir = \"{config_dir}\"\n{files}")
    };

    // At least one file: an otherwise valid API-46 manifest cannot declare the
    // table with an explicit empty list.
    let empty = format!(
        "id = \"dev.example.extension\"\nname = \"Extension\"\nversion = \"0.1.0\"\napi_version = 46\n\n{}",
        manifest(&declared(".agent", "files = []\n"))
    );
    let error = PluginManifest::from_toml_str(&empty)
        .unwrap_err()
        .to_string();
    assert!(error.contains("1 to 16 files"), "{error}");

    let parsed = parse(
        46,
        &manifest(&declared(".agent", &file("ext/a.js", "extensions/a.js"))),
    );
    assert_eq!(
        parsed.agent_integrations[0]
            .extension
            .as_ref()
            .unwrap()
            .files
            .len(),
        1
    );

    // The table belongs to schema 46.
    assert!(!invalid(
        45,
        &manifest(&declared(".agent", &file("ext/a.js", "extensions/a.js")))
    )
    .is_empty());

    for bad in [
        // Config directories and targets stay under the home directory and the
        // agent's config directory.
        declared("/etc/agent", &file("ext/a.js", "extensions/a.js")),
        declared("../agent", &file("ext/a.js", "extensions/a.js")),
        declared(".agent", &file("ext/a.js", "/etc/a.js")),
        declared(".agent", &file("ext/a.js", "../a.js")),
        declared(".agent", &file("../a.js", "extensions/a.js")),
        // One target, once, with no alias or directory prefix.
        declared(
            ".agent",
            &format!(
                "{}{}",
                file("ext/a.js", "extensions/a.js"),
                file("ext/b.js", "extensions/a.js")
            ),
        ),
        declared(
            ".agent",
            &format!(
                "{}{}",
                file("ext/a.js", "extensions/a.js"),
                file("ext/b.js", "extensions/A.js")
            ),
        ),
        declared(
            ".agent",
            &format!(
                "{}{}",
                file("ext/a.js", "extensions/a"),
                file("ext/b.js", "extensions/a/b.js")
            ),
        ),
        declared(
            ".agent",
            &format!(
                "{}{}",
                file("ext/a.js", "extensions/a/b.js"),
                file("ext/b.js", "extensions/a")
            ),
        ),
    ] {
        let errors = invalid(46, &manifest(&bad));
        assert!(
            errors.iter().any(|error| error.contains("extension")),
            "{bad:?}: {errors:?}"
        );
    }
}

#[test]
fn contribution_sections_parse() {
    let m = parse(
        4,
        r#"capabilities = ["session.read", "net", "some.future.cap"]
aoe_version = ">=0.10, <0.12"

[[commands]]
id = "do-thing"
title = "Do Thing"

[[keybinds]]
command = "plugin.acme.kit.do-thing"
key = "Ctrl+K"

[[settings]]
key = "endpoint"
label = "Endpoint"

[[settings]]
key = "enabled"
type = "boolean"
default = true

[[settings]]
key = "retries"
type = "integer"
min = 0
max = 10
default = 3
advanced = true

[[settings]]
key = "mode"
type = "select"
options = ["fast", "slow"]
default = "fast"

[setting_defaults]
"theme.idle_decay_minutes" = 10

[[themes]]
name = "kit-dark"
path = "themes/dark.toml"

[[ui]]
slot = "status-bar"
id = "panel"

[[status]]
id = "queue"
label = "Queue depth"

[[status]]
id = "nolabel"
"#,
    );
    assert!(m.capabilities[0].is_known());
    assert!(!m.capabilities[2].is_known());
    assert_eq!(m.commands.len(), 1);
    assert_eq!(m.keybinds[0].key, "Ctrl+K");
    assert_eq!(m.settings[0].value_type, SettingType::String);
    assert_eq!(m.settings[1].value_type, SettingType::Bool);
    assert_eq!(m.settings[2].min, Some(0));
    assert!(m.settings[2].advanced);
    assert_eq!(m.settings[3].options, ["fast", "slow"]);
    assert_eq!(
        m.setting_defaults.get("theme.idle_decay_minutes"),
        Some(&toml::Value::Integer(10))
    );
    assert_eq!(m.themes[0].path, "themes/dark.toml");
    assert_eq!(m.ui[0].slot, UiSlot::StatusBar);
    assert_eq!(m.status[0].label, "Queue depth");
    assert_eq!(m.status[1].label, "");

    assert!(m.host_compat("0.11.0").is_ok());
    assert!(m.host_compat("0.11.1-nightly.20261108").is_ok());
    assert!(m.host_compat("0.13.0-nightly.20261108").is_err());
    assert!(m.host_compat("0.10.0-rc.1").is_err());
    assert!(m.host_compat("0.11.0-rc.1").is_err());
    assert!(m.host_compat("0.12.0-nightly.20261108").is_err());
    assert!(m.host_compat("0.12.1-nightly.20261108").is_err());
    let err = m.host_compat("0.13.0").unwrap_err();
    assert!(
        err.contains("plugin requires aoe") && err.contains("0.13.0"),
        "{err}"
    );
    assert!(parse(4, "").host_compat("99.0.0").is_ok());
    // A nightly is the stable it builds on, not the unreleased next patch.
    let next = parse(4, "aoe_version = \">=0.11.1\"\n");
    assert!(next.host_compat("0.11.1-nightly.20261108").is_err());
    assert!(next.host_compat("0.11.2-nightly.20261108").is_ok());
}

#[test]
fn runtime_requires_worker_capability() {
    let runtimes = [
        "[runtime]\nkind = \"command\"\ncommand = [\"./worker\"]\n",
        "[runtime]\nkind = \"command\"\nsystem = true\ncommand = [\"worker\"]\n",
        "[runtime]\nkind = \"release-binary\"\nasset = \"worker-${target}.tar.gz\"\n",
    ];
    for version in [2, aoe_plugin_api::API_VERSION] {
        for runtime in runtimes {
            for capabilities in ["", "capabilities = []\n", "capabilities = [\"net\"]\n"] {
                let errors = invalid(version, &format!("{capabilities}{runtime}"));
                assert!(
                    errors.iter().any(|error| error.contains("runtime.worker")),
                    "version {version}, {capabilities}{runtime}: {errors:?}"
                );
            }
            parse(
                version,
                &format!("capabilities = [\"runtime.worker\"]\n{runtime}"),
            );
        }
    }
    parse(2, "capabilities = [\"runtime.worker\"]\n");
}

#[test]
fn ready_markers_require_api_31_and_reject_unusable_text() {
    let declaration = "[[agent_integrations]]\ntool = \"example\"\ncommand = \"example\"\n\
                       [agent_integrations.launch]\n\
                       ready_markers = [\"ask anything\"]\n";

    let parsed = parse(31, declaration);
    let markers = &parsed.agent_integrations[0]
        .launch
        .as_ref()
        .expect("declared")
        .ready_markers;
    assert_eq!(markers, &["ask anything"]);
    assert_eq!(
        &PluginManifest::from_toml_str(&toml::to_string(&parsed).unwrap())
            .expect("round-trips")
            .agent_integrations[0]
            .launch
            .as_ref()
            .expect("declared")
            .ready_markers,
        markers
    );

    let errors = invalid(30, declaration);
    assert!(
        errors
            .iter()
            .any(|error| error.contains("ready_markers requires api_version >= 31")),
        "{errors:?}"
    );

    // Empty and blank markers cannot identify an input box, and no marker may
    // carry control or format characters onto the screen the host matches.
    for marker in ["\"\"", "\"  \"", "\"ask\\u001b[2J\""] {
        let errors = invalid(31, &declaration.replace("\"ask anything\"", marker));
        assert!(
            errors
                .iter()
                .any(|error| error.contains("ready_markers[0] must be a nonempty on-screen string")),
            "{marker}: {errors:?}"
        );
    }

    let too_many: Vec<String> = (0..17).map(|i| format!("\"m{i}\"")).collect();
    let errors = invalid(
        31,
        &declaration.replace("[\"ask anything\"]", &format!("[{}]", too_many.join(", "))),
    );
    assert!(
        errors
            .iter()
            .any(|error| error.contains("at most 16 markers")),
        "{errors:?}"
    );

    // The length cap counts characters, so a 128-character marker of multi-byte
    // screen text fits and one character over does not.
    parse(
        31,
        &declaration.replace("\"ask anything\"", &format!("\"{}\"", "é".repeat(128))),
    );
    let errors = invalid(
        31,
        &declaration.replace("\"ask anything\"", &format!("\"{}\"", "é".repeat(129))),
    );
    assert!(
        errors
            .iter()
            .any(|error| error.contains("ready_markers[0] must be a nonempty on-screen string")),
        "{errors:?}"
    );

    // An empty list declares nothing, so it stays valid before API 31.
    parse(21, &declaration.replace("[\"ask anything\"]", "[]"));
}

#[test]
fn blocked_markers_require_api_36_and_reject_unusable_text() {
    let declaration = "[[agent_integrations]]\ntool = \"example\"\ncommand = \"example\"\n\
                       [agent_integrations.launch]\n\
                       blocked_markers = [\"reached the limit\"]\n";

    let parsed = parse(36, declaration);
    let launch = parsed.agent_integrations[0]
        .launch
        .as_ref()
        .expect("declared");
    assert_eq!(launch.blocked_markers, ["reached the limit"]);
    assert_eq!(
        &PluginManifest::from_toml_str(&toml::to_string(&parsed).unwrap())
            .expect("round-trips")
            .agent_integrations[0]
            .launch
            .as_ref()
            .expect("declared")
            .blocked_markers,
        &["reached the limit"]
    );

    // No published host advertises this floor: the last nightly says 35.
    let errors = invalid(35, declaration);
    assert!(
        errors
            .iter()
            .any(|error| error.contains("blocked_markers requires api_version >= 36")),
        "{errors:?}"
    );

    // A blocked marker is the same kind of value as a ready marker: on-screen
    // text compared against a capture. It holds to the same rules.
    for marker in ["\"\"", "\"  \"", "\"blocked\\u001b[2J\""] {
        let errors = invalid(36, &declaration.replace("\"reached the limit\"", marker));
        assert!(
            errors
                .iter()
                .any(|error| error
                    .contains("blocked_markers[0] must be a nonempty on-screen string")),
            "{marker}: {errors:?}"
        );
    }

    let too_many: Vec<String> = (0..17).map(|i| format!("\"m{i}\"")).collect();
    let errors = invalid(
        36,
        &declaration.replace(
            "[\"reached the limit\"]",
            &format!("[{}]", too_many.join(", ")),
        ),
    );
    assert!(
        errors
            .iter()
            .any(|error| error.contains("blocked_markers must declare at most 16 markers")),
        "{errors:?}"
    );

    // An empty list declares nothing, so it stays valid before API 36.
    parse(35, &declaration.replace("[\"reached the limit\"]", "[]"));
}

#[test]
fn session_id_rejects_invalid_methods_and_timeouts() {
    let runtime = "capabilities = [\"runtime.worker\"]\n\
                   [runtime]\n\
                   kind = \"command\"\n\
                   command = [\".venv/bin/worker\"]\n";
    let body = |session_id: &str| {
        format!(
            "{runtime}[[agent_integrations]]\ntool = \"example\"\ncommand = \"example\"\n\
             [agent_integrations.session_id]\n{session_id}"
        )
    };

    for method in [
        "\"\"",
        "\"example session\"",
        "\"1example\"",
        "\"example..id\"",
    ] {
        let errors = invalid(22, &body(&format!("method = {method}\n")));
        assert!(
            errors
                .iter()
                .any(|error| error.contains("session_id.method must be a worker RPC method name")),
            "{method}: {errors:?}"
        );
    }
    let errors = invalid(
        22,
        &body("method = \"example.session_id\"\nlaunch_method = \"example launch\"\n"),
    );
    assert!(
        errors.iter().any(
            |error| error.contains("session_id.launch_method must be a worker RPC method name")
        ),
        "{errors:?}"
    );
    for timeout in [0, 249, 30_001] {
        let errors = invalid(
            22,
            &body(&format!(
                "method = \"example.session_id\"\ntimeout_ms = {timeout}\n"
            )),
        );
        assert!(
            errors
                .iter()
                .any(|error| error.contains("session_id.timeout_ms must be")),
            "{timeout}: {errors:?}"
        );
    }
    parse(
        22,
        &body("method = \"example.session_id\"\nlaunch_method = \"example.session_id.launch\"\ntimeout_ms = 1000\n"),
    );
}

#[test]
fn runtime_specs_parse() {
    let m = parse(
        2,
        r#"capabilities = ["runtime.worker"]
[runtime]
kind = "command"
command = [".venv/bin/worker"]

[[runtime.build]]
command = ["python3", "-m", "venv", ".venv"]

[[runtime.build]]
command = [".venv/bin/pip", "install", "."]
platforms = ["linux", "macos"]
"#,
    );
    let Some(RuntimeSpec::Command {
        command,
        system,
        build,
    }) = m.runtime
    else {
        panic!("expected command runtime");
    };
    assert_eq!(command, [".venv/bin/worker"]);
    assert!(!system);
    assert!(build[0].platforms.is_empty());
    assert_eq!(build[1].command, [".venv/bin/pip", "install", "."]);
    assert_eq!(build[1].platforms, ["linux", "macos"]);

    let m = parse(
        2,
        "capabilities = [\"runtime.worker\"]\n[runtime]\nkind = \"release-binary\"\nasset = \"thing-${target}.tar.gz\"\nbin = \"thing\"\n",
    );
    let Some(RuntimeSpec::ReleaseBinary { asset, bin }) = m.runtime else {
        panic!("expected release-binary runtime");
    };
    assert_eq!(asset, "thing-${target}.tar.gz");
    assert_eq!(bin.as_deref(), Some("thing"));

    parse(
        2,
        "capabilities = [\"runtime.worker\"]\n[runtime]\nkind = \"command\"\ncommand = [\"uv\", \"run\", \"worker\"]\nsystem = true\n",
    );
    let m = parse(
        5,
        r#"[[screenshots]]
path = "docs/screenshots/dashboard.png"
alt = "Dashboard card"
caption = "The plugin's dashboard card."

[[screenshots]]
path = "media/demo.gif"
alt = "Animated demo"
"#,
    );
    assert_eq!(m.screenshots[0].caption, "The plugin's dashboard card.");
    assert_eq!(m.screenshots[1].caption, "");
    let m = parse(7, "icon = \"git-branch\"\nicon_asset = \"assets/icon.png\"");
    assert_eq!(m.icon.as_deref(), Some("git-branch"));
    assert_eq!(m.icon_asset.as_deref(), Some("assets/icon.png"));
}

#[test]
fn invalid_manifests_report_each_problem() {
    let abs = if cfg!(windows) {
        "C:/tools/worker.exe"
    } else {
        "/usr/bin/worker"
    };
    let abs_runtime = format!("[runtime]\nkind = \"command\"\ncommand = [\"{abs}\"]\n");
    let too_many_screenshots = (0..9)
        .map(|i| format!("[[screenshots]]\npath = \"s{i}.png\"\nalt = \"s{i}\"\n"))
        .collect::<String>();
    let cases: Vec<(u32, &str, &[&str])> = vec![
        (
            2,
            "[[settings]]\nkey = \"mode\"\ntype = \"select\"\n\n[[settings]]\nkey = \"n\"\ntype = \"integer\"\nmin = 9\nmax = 1\n\n[setting_defaults]\n\"nosection\" = 1\n\n[[themes]]\nname = \"\"\npath = \"\"\n",
            &["select", "min must not exceed max", "setting_defaults key", "themes[0].name", "themes[0].path"],
        ),
        (
            2,
            "[[settings]]\nkey = \"retries\"\ntype = \"integer\"\nmin = 0\nmax = 5\ndefault = \"x\"\n\n[[settings]]\nkey = \"n\"\ntype = \"integer\"\nmax = 5\ndefault = 9\n\n[[settings]]\nkey = \"lo\"\ntype = \"integer\"\nmin = 10\ndefault = 1\n\n[[settings]]\nkey = \"mode\"\ntype = \"select\"\noptions = [\"fast\", \"slow\"]\ndefault = \"turbo\"\n",
            &[
                "settings[0].default does not match",
                "settings[1].default 9 is above max 5",
                "settings[2].default 1 is below min 10",
                "settings[3].default \"turbo\" is not one of the options",
            ],
        ),
        (4, "[[status]]\nid = \"\"\nlabel = \"x\"\n", &["status[0].id"]),
        (4, "aoe_version = \"not a range\"\n", &["aoe_version"]),
        (
            3,
            "aoe_version = \">=0.10\"\n\n[[status]]\nid = \"queue\"\n",
            &["status contributions require api_version >= 4", "aoe_version requires api_version >= 4"],
        ),
        (
            2,
            "[runtime]\nkind = \"command\"\ncommand = [\".venv/bin/worker\"]\n\n[[runtime.build]]\ncommand = [\"\"]\nplatforms = [\"linux\", \"plan9\"]\n",
            &["runtime.build[0].command", "plan9"],
        ),
        (
            2,
            "[runtime]\nkind = \"command\"\ncommand = [\"worker\"]\n",
            &["plugin-relative"],
        ),
        (2, &abs_runtime, &["plugin-relative"]),
        (
            2,
            "[runtime]\nkind = \"command\"\ncommand = [\".venv/bin/worker\"]\nsystem = true\n",
            &["system = true"],
        ),
        (2, "[runtime]\nkind = \"command\"\ncommand = []\n", &["runtime command must not be empty"]),
        (2, "[runtime]\nkind = \"command\"\ncommand = [\"\"]\n", &["empty arguments"]),
        (
            2,
            "[[commands]]\nid = \"\"\n\n[[keybinds]]\ncommand = \"\"\nkey = \"\"\n\n[[ui]]\nslot = \"status-bar\"\n",
            &["commands[0].id", "keybinds[0].command", "ui[0].id"],
        ),
        (
            7,
            "[[ui]]\nslot = \"composer-action\"\nid = \"voice\"\n",
            &["composer-action UI slots require api_version >= 8"],
        ),
        (
            24,
            "[[ui]]\nslot = \"composer-status\"\nid = \"ctx\"\n",
            &["composer-status UI slots require api_version >= 25"],
        ),
        (4, "[[screenshots]]\npath = \"a.png\"\nalt = \"a\"\n", &["screenshots require api_version >= 5"]),
        (5, "[[screenshots]]\npath = \"a.png\"\nalt = \"   \"\n", &["alt must not be empty"]),
        (5, &too_many_screenshots, &["at most 8 screenshots"]),
        (6, "icon = \"git-branch\"\n", &["icon requires api_version >= 7"]),
        (6, "icon_asset = \"assets/icon.png\"\n", &["icon_asset requires api_version >= 7"]),
    ];
    for (api, body, expected) in &cases {
        let messages = invalid(*api, body);
        for e in *expected {
            assert!(
                messages.iter().any(|m| m.contains(e)),
                "{e:?} not in {messages:?}"
            );
        }
    }
    match PluginManifest::from_toml_str(
        "id = \"a.b\"\nname = \"\"\nversion = \"\"\napi_version = 2\n",
    ) {
        Err(ManifestError::Invalid(m)) => {
            assert!(m.iter().any(|m| m.contains("name")), "{m:?}");
            assert!(m.iter().any(|m| m.contains("version must")), "{m:?}");
        }
        other => panic!("expected Invalid, got {other:?}"),
    }

    for bad in [
        "https://tracker.example.com/x.png",
        "/etc/passwd.png",
        "../secrets.png",
        "a/../../b.png",
        "C:/Windows/x.png",
        "no-extension",
        "evil.svg",
    ] {
        let m = invalid(
            5,
            &format!("[[screenshots]]\npath = \"{bad}\"\nalt = \"x\"\n"),
        );
        assert!(
            m.iter()
                .any(|e| e.contains("must be a repository-relative image path")),
            "{bad}"
        );
        let m = invalid(7, &format!("icon_asset = \"{bad}\"\n"));
        assert!(
            m.iter().any(|e| e.contains("icon_asset")
                && e.contains("must be a repository-relative image path")),
            "{bad}"
        );
    }
    for bad in ["GitHub", "git_branch", "-git", "git--branch", ""] {
        let m = invalid(7, &format!("icon = \"{bad}\"\n"));
        assert!(
            m.iter()
                .any(|e| e.contains("must be a lucide kebab-case icon name")),
            "{bad}"
        );
    }
}

#[test]
fn hard_parse_errors() {
    let unsupported = PluginManifest::from_toml_str(&manifest(9999, "")).unwrap_err();
    assert!(
        matches!(
            unsupported,
            ManifestError::UnsupportedApiVersion { found: 9999, .. }
        ),
        "{unsupported:?}"
    );
    // Removed slots (#3054) must fail rather than load inert.
    for body in [
        "frobnicate = true\n".to_string(),
        "[[panes]]\nid = \"x\"\ntitle = \"x\"\n".to_string(),
        "[[ui]]\nslot = \"sidebar\"\nid = \"panel\"\n".to_string(),
        "[[ui]]\nslot = \"settings-page\"\nid = \"panel\"\n".to_string(),
        "[[ui]]\nslot = \"tool-card-badge\"\nid = \"panel\"\n".to_string(),
    ] {
        let err = PluginManifest::from_toml_str(&manifest(13, &body)).unwrap_err();
        assert!(matches!(err, ManifestError::Parse(_)), "{body}: {err:?}");
    }
}

#[test]
fn path_icon_and_hash_helpers() {
    for (toml_slot, slot) in [
        ("status-bar", UiSlot::StatusBar),
        ("row-badge", UiSlot::RowBadge),
        ("pane", UiSlot::Pane),
        ("composer-action", UiSlot::ComposerAction),
        ("composer-status", UiSlot::ComposerStatus),
        ("home-pane", UiSlot::HomePane),
        ("notification", UiSlot::Notification),
    ] {
        assert_eq!(slot.as_str(), toml_slot);
    }
    assert!(screenshot_path_ok("docs/shot.png"));
    assert!(screenshot_path_ok("a/b/c.gif"));
    for bad in [
        "docs\\shot.png",
        "..\\x.png",
        "C:\\x.png",
        "/abs.png",
        "https://x/y.png",
        "a/../b.png",
        "noext",
        "evil.svg",
        "",
    ] {
        assert!(!screenshot_path_ok(bad), "{bad:?}");
    }
    assert!(lucide_icon_name_ok("git-branch"));
    assert!(lucide_icon_name_ok("puzzle"));
    for bad in ["GitHub", "git_branch", "-git", "git-", "git--branch", ""] {
        assert!(!lucide_icon_name_ok(bad), "{bad:?}");
    }
    let bytes = b"id = \"acme.thing\"\n";
    let a = PluginManifest::hash_bytes(bytes);
    assert_eq!(a, PluginManifest::hash_bytes(bytes));
    assert!(a.starts_with("sha256:"));
    assert_ne!(a, PluginManifest::hash_bytes(b"different"));
}

#[test]
fn suggestions_require_current_schema_and_worker() {
    let worker = "capabilities = [\"runtime.worker\"]\n[runtime]\nkind = \"command\"\ncommand = [\"./worker\"]\n";
    let body = format!(
        "{worker}[suggestions]\n[[suggestions.sources]]\ncriterion = \"review_requested\"\nlabel = \"Review requests\"\nvariables = [\"pr_number\", \"repo\"]\n[[suggestions.sources]]\ncriterion = \"ci_failed\"\nlabel = \"Failing checks\"\ndefault_enabled = false\n"
    );
    let spec = parse(23, &body).suggestions.expect("declared");
    assert_eq!(spec.sources.len(), 2);
    assert_eq!(spec.sources[0].variables, vec!["pr_number", "repo"]);
    assert!(spec.sources[0].default_enabled);
    assert!(!spec.sources[1].default_enabled);
    assert!(parse(23, "").suggestions.is_none());

    let source = "[[suggestions.sources]]\ncriterion = \"a\"\nlabel = \"A\"\n";
    let long = "x".repeat(257);
    let cases = [
        (22, body.clone(), "api_version >= 23"),
        (
            23,
            format!("{worker}[suggestions]\n"),
            "at least one source",
        ),
        (23, source.to_string(), "runtime worker"),
        (
            23,
            format!("[runtime]\nkind = \"command\"\ncommand = [\"./w\"]\n{source}"),
            "runtime.worker capability",
        ),
        (23, format!("{worker}{source}{source}"), "duplicate"),
        (
            23,
            format!("{worker}[[suggestions.sources]]\ncriterion = \"{long}\"\nlabel = \"A\"\n"),
            "at most 256 bytes",
        ),
        (
            23,
            format!("{worker}[[suggestions.sources]]\ncriterion = \"a\"\nlabel = \" \"\n"),
            "needs a label",
        ),
        (
            23,
            format!("{worker}{source}variables = [\"Pr-Number\"]\n"),
            "[a-z0-9_]+",
        ),
        (
            23,
            format!("{worker}{source}variables = [\"repo\", \"repo\"]\n"),
            "duplicate variables",
        ),
    ];
    for (version, body, expected) in cases {
        assert!(
            invalid(version, &body).iter().any(|e| e.contains(expected)),
            "expected {expected:?} for {body:?}"
        );
    }
}

#[test]
fn suggestion_items_reject_host_owned_fields() {
    let item = |extra: serde_json::Value| {
        let mut v = serde_json::json!({
            "id":"w", "title":"W", "reason":"r", "source_url":"https://example.com/1",
            "source_ref":"x", "preview":"p", "criterion":"c",
            "draft":{"title":"W","prompt":"Do"}
        });
        v.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        serde_json::from_value::<aoe_plugin_api::Suggestion>(v)
    };
    assert!(item(serde_json::json!({})).is_ok());
    assert!(item(serde_json::json!({"variables":{"repo":"a/b"}})).is_ok());
    assert!(item(serde_json::json!({"provider_id":"forged"})).is_err());
    assert!(!item(serde_json::json!({})).unwrap().stale);
    assert!(item(serde_json::json!({"stale":true})).unwrap().stale);
}

const HOOKS: &str = "[agent_integrations.hooks]\n\
    settings_rel_path = \".example/settings.json\"\n\
    config_dir_env_var = \"EXAMPLE_CONFIG_DIR\"\n\
    format = \"json_settings\"\n\
    [[agent_integrations.hooks.events]]\n\
    event = \"PreToolUse\"\n\
    status = \"running\"\n\
    waiting_tools = [\"AskUserQuestion\"]\n\
    [[agent_integrations.hooks.events]]\n\
    event = \"Notification\"\n\
    matcher = \"permission_prompt\"\n\
    status = \"waiting\"\n";
const TRUST: &str = "[agent_integrations.trust]\n\
    file = \".example.json\"\n\
    location = \"config_dir_or_home\"\n\
    config_dir_env_var = \"EXAMPLE_CONFIG_DIR\"\n\
    pointer = \"/projects/{path}/trusted\"\n\
    value = true\n\
    sandbox = \"always\"\n";

fn agent(tables: &str) -> String {
    format!(
        "[[agent_integrations]]\ntool = \"example\"\ncommand = \"example\"\n\
         [agent_integrations.launch.container_env]\nEXAMPLE_CONFIG_DIR = \"/opt/example\"\n{tables}"
    )
}

const PROFILE: &str = r#"
[[agent_integrations]]
tool = "example"
command = "example"
[agent_integrations.profile]
parent_meta_namespaces = ["example"]
supports_subagents = true
todos = true
subagent_tool_names = ["Task"]
mcp_prefixes = ["mcp__"]
memory_path_regex = "(^|/)\\.example/memory/[^/]+\\.md$"
[agent_integrations.profile.card_aliases]
execute = ["Bash"]
[agent_integrations.profile.special_titles]
skill_names = ["Skill"]
"#;

#[test]
fn agent_profile_round_trips_and_rejects_unknown_fields() {
    let m = parse(35, PROFILE);
    let profile = m.agent_integrations[0].profile.as_ref().unwrap();
    assert_eq!(profile.subagent_tool_names, ["Task"]);
    assert_eq!(profile.card_aliases.execute, ["Bash"]);
    assert_eq!(profile.special_titles.skill_names, ["Skill"]);
    assert!(profile.supports_subagents && !profile.skills);
    let reparsed = PluginManifest::from_toml_str(&toml::to_string(&m).unwrap()).unwrap();
    assert_eq!(reparsed.agent_integrations[0], m.agent_integrations[0]);

    // The removed schedule and harness lists still parse, at any api_version.
    let deprecated = PROFILE.replace(
        "skill_names = [\"Skill\"]\n",
        "skill_names = [\"Skill\"]\nschedule_names = [\"Cron\"]\nharness_names = [\"Run\"]\n",
    );
    for api in [35, aoe_plugin_api::API_VERSION] {
        parse(api, &deprecated);
    }

    for extra in [
        "key = \"x\"\n",
        "oneshot_gate = \"x\"\n",
        "native_config_agent = \"x\"\n",
    ] {
        let body = PROFILE.replace("todos = true\n", &format!("todos = true\n{extra}"));
        let err = PluginManifest::from_toml_str(&manifest(32, &body)).unwrap_err();
        assert!(err.to_string().contains("unknown field"), "{extra}: {err}");
    }
}

#[test]
fn agent_profile_execution_fields_need_api_57_acp_and_slash_tokens() {
    const EXECUTION: &str = "[agent_integrations.profile]\nclear_aliases = [\"/reset\"]\n\
        compact_aliases = [\"/squash\"]\nclear_requires_driven_reset = true\n\
        yolo_mode_id = \"bypass\"\nlegacy_mode_fallback = false\n";
    let body = acp_body(&format!("{EXECUTION}{ACP}"));
    let profile = parse(57, &body).agent_integrations[0]
        .profile
        .clone()
        .unwrap();
    assert_eq!(profile.clear_aliases, ["/reset"]);
    assert_eq!(profile.yolo_mode_id.as_deref(), Some("bypass"));
    assert_eq!(profile.legacy_mode_fallback, Some(false));
    let errors = invalid(56, &body);
    let want = "profile execution fields require api_version >= 57";
    assert!(errors.iter().any(|e| e.contains(want)), "{errors:?}");
    let errors = invalid(57, &agent(EXECUTION));
    let want = "profile execution fields require acp";
    assert!(errors.iter().any(|e| e.contains(want)), "{errors:?}");

    for (fields, want) in [
        ("clear_aliases = [\"reset\"]", "clear_aliases"),
        ("clear_aliases = [\"/re set\"]", "clear_aliases"),
        ("compact_aliases = [\"/\"]", "compact_aliases"),
        (
            "clear_aliases = [\"/x\"]\ncompact_aliases = [\"/x\"]",
            "overlap",
        ),
        ("yolo_mode_id = \"by pass\"", "yolo_mode_id"),
    ] {
        let body = acp_body(&format!("[agent_integrations.profile]\n{fields}\n{ACP}"));
        let errors = invalid(57, &body);
        assert!(
            errors.iter().any(|e| e.contains(want)),
            "{fields}: {errors:?}"
        );
    }
}

#[test]
fn agent_profile_mcp_title_separator_needs_api_49_and_is_bounded() {
    let with = |separator: &str| {
        PROFILE.replace(
            "todos = true\n",
            &format!("todos = true\nmcp_title_separator = \"{separator}\"\n"),
        )
    };
    let m = parse(49, &with(": "));
    let profile = m.agent_integrations[0].profile.as_ref().unwrap();
    assert_eq!(profile.mcp_title_separator.as_deref(), Some(": "));
    let errors = invalid(48, &with(": "));
    assert!(
        errors.iter().any(|e| e.contains(
            "agent_integrations[0].profile.mcp_title_separator requires api_version >= 49"
        )),
        "api_version 48 must refuse mcp_title_separator: {errors:?}"
    );
    // A name character in the separator would let it split inside a server or tool name.
    for separator in ["", " ", ": :: ", "a", "__", "-", ".", ":\\u001b"] {
        let errors = invalid(49, &with(separator));
        assert!(
            errors
                .iter()
                .any(|e| e.contains("agent_integrations[0].profile.mcp_title_separator must")),
            "{separator:?}: {errors:?}"
        );
    }
}

#[test]
fn agent_profile_help_needs_api_74_and_is_bounded() {
    let with = |extra: &str| PROFILE.replace("todos = true\n", &format!("todos = true\n{extra}\n"));
    let ok = with(
        "use_agent_wording = false\n\
         sign_in = { command = \"x login\", api_key_env = \"X_API_KEY\", sandbox_command = \"x login --device\" }\n\
         startup_error_hints = [{ match = \"failed to launch\", title = \"T\", body = \"B\", docs_url = \"https://e.com/#a\" }]",
    );
    let profile = parse(74, &ok).agent_integrations[0]
        .profile
        .clone()
        .unwrap();
    assert_eq!(
        profile.sign_in.unwrap().sandbox_command.as_deref(),
        Some("x login --device")
    );
    assert_eq!(profile.startup_error_hints[0].pattern, "failed to launch");
    parse(
        74,
        &with("startup_error_hints = [{ match = \"fail\", title = \"T\", body = \"B\" }]"),
    );
    let errors = invalid(73, &ok);
    assert!(
        errors
            .iter()
            .any(|e| e.contains("require api_version >= 74")),
        "{errors:?}"
    );
    for (extra, want) in [
        ("sign_in = { command = \" \", api_key_env = \"K\" }", "sign_in.command"),
        ("sign_in = { command = \"x\", api_key_env = \"1K\" }", "sign_in.api_key_env"),
        ("startup_error_hints = [{ match = \"\", title = \"T\", body = \"B\" }]", ".match must be"),
        ("startup_error_hints = [{ match = \"abc\", title = \"T\", body = \"B\" }]", ".match must be"),
        ("startup_error_hints = [{ match = \"abc \", title = \"T\", body = \"B\" }]", ".match must be"),
        (
            "startup_error_hints = [{ match = \"fail\", title = \"T\", body = \"B\", docs_url = \"javascript:alert(1)\" }]",
            "docs_url",
        ),
    ] {
        let errors = invalid(74, &with(extra));
        assert!(errors.iter().any(|e| e.contains(want)), "{extra}: {errors:?}");
    }
}

#[test]
fn agent_profile_startup_banner_needs_api_75_and_is_bounded() {
    let with = |banner: &str| {
        PROFILE.replace(
            "todos = true\n",
            &format!("todos = true\nstartup_banner = {banner}\n"),
        )
    };
    let lines = |n: usize| format!("{{ lines = [{}] }}", vec!["\"a\""; n].join(", "));
    let ok = with("{ lines = [\"^[│╭]\"] }");
    parse(75, &ok);
    parse(75, &with(&lines(32)));
    parse(
        75,
        &with(&format!("{{ lines = [\"{}\"] }}", "a".repeat(256))),
    );
    let unset =
        serde_json::to_value(aoe_plugin_api::agent_integration::AgentProfileDeclaration::default())
            .unwrap();
    assert!(unset.get("startup_banner").is_none());
    let errors = invalid(74, &ok);
    let want = "startup_banner requires api_version >= 75";
    assert!(errors.iter().any(|e| e.contains(want)), "{errors:?}");
    let mut cases = vec![(lines(0), "startup_banner"), (lines(33), "startup_banner")];
    for bad in ["", "a\\u001b", &"é".repeat(129)] {
        cases.push((format!("{{ lines = [\"{bad}\"] }}"), "startup_banner.lines"));
        let gated = format!("{{ gate = \"{bad}\", lines = [\"a\"] }}");
        cases.push((gated, "startup_banner.gate"));
    }
    cases.extend([
        (
            "{ lines = [\"a\", \"(unclosed\"] }".into(),
            "startup_banner.lines has an invalid pattern `(unclosed`: error: unclosed group",
        ),
        (
            "{ gate = \"(unclosed\", lines = [\"a\"] }".into(),
            "startup_banner.gate has an invalid pattern `(unclosed`: error: unclosed group",
        ),
    ]);
    for (banner, want) in cases {
        let errors = invalid(75, &with(&banner));
        assert!(
            errors.iter().any(|e| e.contains(want)),
            "{banner}: {errors:?}"
        );
    }
}

#[test]
fn agent_profile_is_validated() {
    let with = |extra: &str| PROFILE.replace("todos = true\n", &format!("todos = true\n{extra}\n"));
    let with_regex = |regex: &str| {
        PROFILE.replace(
            "memory_path_regex = \"(^|/)\\\\.example/memory/[^/]+\\\\.md$\"",
            &format!("memory_path_regex = \"{regex}\""),
        )
    };
    let long = "x".repeat(129);
    let many = (0..33)
        .map(|n| format!("\"a{n}\""))
        .collect::<Vec<_>>()
        .join(", ");
    let cases = [
        (with("skills = true"), None),
        ("".to_string(), None),
        (
            PROFILE.replace("[\"mcp__\"]", "[\"\"]"),
            Some("mcp_prefixes"),
        ),
        (
            PROFILE.replace("[\"mcp__\"]", "[\"a\\u001b\"]"),
            Some("mcp_prefixes"),
        ),
        (
            PROFILE.replace("[\"mcp__\"]", &format!("[\"{long}\"]")),
            Some("mcp_prefixes"),
        ),
        (
            PROFILE.replace("[\"mcp__\"]", &format!("[{many}]")),
            Some("mcp_prefixes"),
        ),
        (
            PROFILE.replace("[\"Bash\"]", "[\"Bash\", \"Bash\"]"),
            Some("card_aliases.execute"),
        ),
        (
            PROFILE.replace("\"(^|/)", "\"(unclosed"),
            Some("memory_path_regex"),
        ),
        (with_regex(r"(a+)+"), Some("must not repeat a group")),
        (
            with_regex(r"((a|b*)c){2,}"),
            Some("must not repeat a group"),
        ),
        (
            PROFILE.replace("\"(^|/)", &format!("\"{}", "a".repeat(257))),
            Some("memory_path_regex"),
        ),
        (with_regex(r"(a|b)?"), Some("must not repeat a group")),
        (with_regex(r"(a|b){2}"), Some("must not repeat a group")),
        (with_regex(r"(?:a+){3}"), Some("must not repeat a group")),
        (
            PROFILE.replace("\"(^|/)", "\"(?i)a"),
            Some("memory_path_regex"),
        ),
        (
            PROFILE.replace("\"(^|/)", "\"(?P<n>a)"),
            Some("memory_path_regex"),
        ),
        (
            PROFILE.replace("\"(^|/)", "\"\\\\Aa"),
            Some("memory_path_regex"),
        ),
        (
            PROFILE.replace("\"(^|/)", "\"a\\\\z"),
            Some("memory_path_regex"),
        ),
        (
            PROFILE.replace("\"(^|/)", "\"a\\\\Z"),
            Some("memory_path_regex"),
        ),
        (
            PROFILE.replace("\"(^|/)", "\"(?>a)"),
            Some("memory_path_regex"),
        ),
        (
            PROFILE.replace("\"(^|/)", "\"\\\\p{L}"),
            Some("memory_path_regex"),
        ),
        (
            PROFILE.replace("\"(^|/)", "\"\\\\P{L}"),
            Some("memory_path_regex"),
        ),
        (
            PROFILE.replace("\"(^|/)", "\"\\\\pL"),
            Some("memory_path_regex"),
        ),
        (
            PROFILE.replace("\"(^|/)", "\"[\\\\p{L}]"),
            Some("memory_path_regex"),
        ),
        (
            PROFILE.replace("\"(^|/)", "\"\\\\x{41}"),
            Some("memory_path_regex"),
        ),
        (
            PROFILE.replace("\"(^|/)", "\"\\\\u{41}"),
            Some("memory_path_regex"),
        ),
        (
            PROFILE.replace("\"(^|/)", "\"\\\\U00000041"),
            Some("memory_path_regex"),
        ),
        (
            PROFILE.replace("\"(^|/)", "\"\\\\a"),
            Some("memory_path_regex"),
        ),
        (
            PROFILE.replace("\"(^|/)", "\"\\\\<a"),
            Some("memory_path_regex"),
        ),
        (
            PROFILE.replace("\"(^|/)", "\"a\\\\>"),
            Some("memory_path_regex"),
        ),
        (
            PROFILE.replace("\"(^|/)", "\"\\\\b{start}"),
            Some("memory_path_regex"),
        ),
        (
            PROFILE.replace("\"(^|/)", "\"a\\\\d"),
            Some("Rust-only escapes"),
        ),
        (
            PROFILE.replace("\"(^|/)", "\"\\\\w+"),
            Some("Rust-only escapes"),
        ),
        (
            PROFILE.replace("\"(^|/)", "\"\\\\Wa"),
            Some("Rust-only escapes"),
        ),
        (
            PROFILE.replace("\"(^|/)", "\"[\\\\d]"),
            Some("Rust-only escapes"),
        ),
        (
            PROFILE.replace("\"(^|/)", "\"a\\\\b"),
            Some("Rust-only escapes"),
        ),
        (
            PROFILE.replace("\"(^|/)", "\"\\\\Ba"),
            Some("Rust-only escapes"),
        ),
        (
            PROFILE.replace("\"(^|/)", "\"\\\\sa"),
            Some("Rust-only escapes"),
        ),
        (
            PROFILE.replace("\"(^|/)", "\"\\\\Sa"),
            Some("Rust-only escapes"),
        ),
        (
            PROFILE.replace("\"(^|/)", "\"[]a]"),
            Some("Rust-only escapes"),
        ),
        (
            PROFILE.replace("\"(^|/)", "\"[^]a]"),
            Some("Rust-only escapes"),
        ),
        (
            PROFILE.replace("\"(^|/)", "\"^a*a*a*b$"),
            Some("memory_path_regex"),
        ),
        (
            PROFILE.replace("\"(^|/)", "\"a+a+a+"),
            Some("memory_path_regex"),
        ),
        (
            PROFILE.replace("\"(^|/)", "\"a{1,}b{1,}c{2,}"),
            Some("memory_path_regex"),
        ),
        (
            PROFILE.replace("\"(^|/)", "\"(?:a)(?P<n>b)"),
            Some("memory_path_regex"),
        ),
        (
            PROFILE.replace(
                "\"(^|/)",
                &format!("\"{}{}", "a?".repeat(36), "a".repeat(36)),
            ),
            Some("memory_path_regex"),
        ),
        (with_regex(r"a?b?c?"), Some("at most 2 quantifiers")),
        (with_regex(r"a+*"), Some("stack a second quantifier")),
        (with_regex(r"a*+"), Some("stack a second quantifier")),
        (with_regex(r"a{2}+"), Some("stack a second quantifier")),
        (with_regex(r"a+{2}"), Some("stack a second quantifier")),
        (with_regex(r"a+?*"), Some("stack a second quantifier")),
        (with_regex("[😀-🙏]"), Some("printable ASCII regex")),
        (with_regex("é"), Some("printable ASCII regex")),
        (
            PROFILE.replace("\"(^|/)", "\"[[:alpha:]]"),
            Some("memory_path_regex"),
        ),
        (
            PROFILE.replace("\"(^|/)", "\"[a[b]]"),
            Some("memory_path_regex"),
        ),
        (
            PROFILE.replace("\"(^|/)", "\"[a-z&&[^b]]"),
            Some("memory_path_regex"),
        ),
        (
            PROFILE.replace("\"(^|/)", "\"[a-z--b]"),
            Some("memory_path_regex"),
        ),
        (
            PROFILE.replace("\"(^|/)", "\"[a~~b]"),
            Some("memory_path_regex"),
        ),
        // Allowed: the core Claude regex (two quantifiers), lazy quantifiers counted once,
        // and `(?:` not counted.
        (
            with_regex(r"/\\.claude/projects/[^/]+/memory/.*\\.md$"),
            None,
        ),
        (with_regex(r"a{1,3}b{2}d\\."), None),
        (with_regex(r"a?b?"), None),
        (with_regex(r"a*?b+?"), None),
        (with_regex(r"a??"), None),
        (with_regex(r"a+b*"), None),
        (with_regex(r"[a&b~c-]x"), None),
        (with_regex(r"[\\]a]x"), None),
        (with_regex(r"[ \\t]x"), None),
        (with_regex(r"[a]]"), None),
        (with_regex(r"(?:a)b+c?"), None),
        (
            PROFILE.replace("command = \"example\"\n", ""),
            Some("profile requires command"),
        ),
    ];
    for (body, want) in cases {
        let body = if body.is_empty() {
            PROFILE.to_string()
        } else {
            body
        };
        match want {
            None => {
                parse(35, &body);
            }
            Some(want) => {
                let errors = invalid(35, &body);
                assert!(
                    errors.iter().any(|e| e.contains(want)),
                    "{want}: {errors:?}"
                );
            }
        }
    }
}

#[test]
fn tool_presentations_are_validated() {
    let entry = |title: &str, body: &str| {
        format!("[agent_integrations.profile.tool_presentations.\"{title}\"]\n{body}\n")
    };
    let table = |title: &str, body: &str| acp_body(&format!("{}{ACP}", entry(title, body)));
    let ok = table("Wake", "label = \"Wake\"");
    let titles = (0..33)
        .map(|n| format!("[agent_integrations.profile.tool_presentations.t{n}]\n"))
        .collect::<String>();
    let cases = [
        (
            ok.clone(),
            68,
            "tool_presentations requires api_version >= 74",
        ),
        (
            agent(&entry("Wake", "label = \"Wake\"")),
            74,
            "tool_presentations require acp",
        ),
        (format!("{PROFILE}{titles}"), 74, "at most 32 tools"),
        (table(&"x".repeat(65), ""), 74, "at most 64 bytes"),
        (table("Wake", "icon = \"Bad_Icon\""), 74, ".icon"),
        (table("Wake", "label = \"\""), 74, ".label"),
        (
            table("Wake", "primary_args = [\"a\", \"b\", \"c\", \"d\", \"e\"]"),
            74,
            ".primary_args",
        ),
        (
            table("Wake", &format!("primary_args = [\"{}\"]", "a".repeat(65))),
            74,
            ".primary_args",
        ),
        (
            table(
                "Wake",
                "chips = [\"1\", \"2\", \"3\", \"4\", \"5\", \"6\", \"7\"]",
            ),
            74,
            ".chips",
        ),
        (
            table("Wake", "primary_templates = [\"{a}\", \"{b}\", \"{c}\"]"),
            74,
            ".primary_templates",
        ),
        (
            table(
                "Wake",
                &format!("primary_templates = [\"{{a}}{}\"]", "x".repeat(94)),
            ),
            74,
            ".primary_templates",
        ),
        (
            table("Wake", "primary_templates = [\"no placeholder\"]"),
            74,
            ".primary_templates",
        ),
        (
            table("Wake", "primary_templates = [\"{a:flag}\"]"),
            74,
            ".primary_templates",
        ),
        (
            table("Wake", "primary_templates = [\"{a:hours}\"]"),
            74,
            ".primary_templates",
        ),
        (
            table("Wake", "primary_templates = [\"{a\"]"),
            74,
            ".primary_templates",
        ),
        (
            table("Wake", "primary_templates = [\"{a}: '\\\"'\"]"),
            74,
            ".primary_templates",
        ),
        (
            table(
                "Wake",
                &format!("fallback_primary = \"{}\"", "x".repeat(49)),
            ),
            74,
            ".fallback_primary",
        ),
        (
            table(
                "Wake",
                "chip_templates = [\"{a}\", \"{b}\", \"{c}\", \"{d}\"]",
            ),
            74,
            ".chip_templates",
        ),
        (
            table(
                "Wake",
                &format!("chip_templates = [\"{{a}}{}\"]", "x".repeat(46)),
            ),
            74,
            ".chip_templates",
        ),
        (
            table("Wake", "omit_args = [\"a\", \"b\", \"c\"]"),
            74,
            ".omit_args",
        ),
        (
            table("Wake", &format!("omit_args = [\"{}\"]", "a".repeat(49))),
            74,
            ".omit_args",
        ),
    ];
    parse(
        74,
        &table(
            "Wake",
            "primary_templates = [\"in {d:duration}: {r}\"]\nfallback_primary = \"later\"\n\
             chip_templates = [\"{p:flag}\", \"{t:duration_ms}\"]\nomit_args = [\"prompt\"]",
        ),
    );
    parse(74, &ok);
    for (body, api, want) in cases {
        let errors = invalid(api, &body);
        assert!(
            errors.iter().any(|e| e.contains(want)),
            "{want}: {errors:?}"
        );
    }
}

#[test]
fn hooks_declarations_are_validated() {
    let with = |from: &str, to: &str| agent(&HOOKS.replace(from, to));
    let cases = [
        (with(".example/settings.json", "/etc/settings.json"), "settings_rel_path"),
        (with(".example/settings.json", "../settings.json"), "settings_rel_path"),
        (with(".example/settings.json", ".example/./settings.json"), "settings_rel_path"),
        (with(".example/settings.json", ""), "settings_rel_path"),
        (with(".example/settings.json", ".zshrc"), "settings_rel_path"),
        (with(".example/settings.json", ".example:invalid/settings.json"), "settings_rel_path"),
        (with(".example/settings.json", ".ex,ample/settings.json"), "settings_rel_path"),
        (with(".example/settings.json", ".ex\\\\ample/settings.json"), "settings_rel_path"),
        (with(".example/settings.json", ".example/.zshrc"), "settings_rel_path"),
        (with(".example/settings.json", "settings.json"), "settings_rel_path"),
        (with("EXAMPLE_CONFIG_DIR", "1BAD"), "config_dir_env_var"),
        (with("\"PreToolUse\"", "\"Bogus\""), "events[0].event"),
        (with("json_settings", "toml"), "unknown variant"),
        (with("status = \"running\"", "status = \"busy\""), "unknown variant"),
        (
            agent(&format!(
                "{HOOKS}[[agent_integrations.hooks.events]]\nevent = \"Stop\"\n"
            )),
            "needs a status or an identity_field",
        ),
        (
            agent(&format!(
                "{HOOKS}[[agent_integrations.hooks.events]]\nevent = \"Notification\"\nmatcher = \"permission_prompt\"\n"
            )),
            "repeats an event and matcher",
        ),
        (
            agent(
                "[agent_integrations.hooks]\nsettings_rel_path = \".x/s.json\"\nformat = \"json_settings\"\nevents = []\n",
            ),
            "hooks.events must hold",
        ),
    ];
    for (body, want) in cases {
        match PluginManifest::from_toml_str(&manifest(28, &body)) {
            Err(error) => assert!(error.to_string().contains(want), "{want}: {error}"),
            Ok(_) => panic!("{want}: should be rejected\n{body}"),
        }
    }
    // The same event may repeat with different matchers.
    parse(28, &agent(&format!("{HOOKS}[[agent_integrations.hooks.events]]\nevent = \"Notification\"\nmatcher = \"idle_prompt\"\nstatus = \"idle\"\n")));
}

#[test]
fn named_group_hooks_need_api_58_and_refuse_waiting_tools() {
    let named = HOOKS
        .replace("json_settings", "json_named_groups")
        .replace("waiting_tools = [\"AskUserQuestion\"]\n", "");
    // A json_settings declaration, so only the identity field needs API 58.
    let root = HOOKS.replace(
        "status = \"waiting\"",
        "status = \"waiting\"\nidentity_field = \"root_conversation_id\"",
    );
    let invocation = HOOKS.replace("\"PreToolUse\"", "\"PreInvocation\"");
    for body in [&named, &root, &invocation] {
        let errors = invalid(57, &agent(body)).join("\n");
        assert!(
            errors.contains("require api_version >= 58"),
            "{body}: {errors}"
        );
        parse(58, &agent(body));
    }
    let waiting = invalid(
        58,
        &agent(&HOOKS.replace("json_settings", "json_named_groups")),
    );
    assert!(
        waiting
            .iter()
            .any(|error| error.contains("waiting_tools is not supported")),
        "{waiting:?}"
    );
}

#[test]
fn home_trust_files_and_list_appends_need_api_59() {
    let home = TRUST
        .replace("config_dir_or_home", "home")
        .replace("config_dir_env_var = \"EXAMPLE_CONFIG_DIR\"\n", "")
        .replace(".example.json", ".example/cli/settings.json");
    let append = TRUST
        .replace("/projects/{path}/trusted", "/trustedWorkspaces/-")
        .replace("value = true", "value = \"{path}\"");
    for body in [&home, &append] {
        let errors = invalid(58, &agent(body)).join("\n");
        assert!(
            errors.contains("require api_version >= 59"),
            "{body}: {errors}"
        );
        parse(59, &agent(body));
    }
    for (body, want) in [
        (
            TRUST.replace("config_dir_or_home", "home"),
            "not supported with location",
        ),
        (home.replace(".example/cli", "../cli"), "trust.file"),
        (
            append.replace("value = \"{path}\"", "value = true"),
            "trust.value must be",
        ),
        (
            append.replace("/trustedWorkspaces/-", "/-"),
            "trust.pointer",
        ),
    ] {
        let errors = invalid(59, &agent(&body)).join("\n");
        assert!(errors.contains(want), "{want}: {errors}");
    }

    // In either direction, with the hooks file moved by its variable (so only the host
    // paths meet) or not (so the sandbox paths meet too).
    for variable in ["config_dir_env_var = \"EXAMPLE_CONFIG_DIR\"\n", ""] {
        for (hooks, trust, ok) in [
            ("a/hooks.json", "a/hooks.json/trust.json", false),
            ("a/b.json/hooks.json", "a/b.json", false),
            ("a/hooks.json", "a/hooks.json", false),
            ("a/hooks.json", "a/hooks.json.d/trust.json", true),
            ("a/hooks.json", "a/trust.json", true),
        ] {
            let hooks_table = HOOKS
                .replace(".example/settings.json", hooks)
                .replace("config_dir_env_var = \"EXAMPLE_CONFIG_DIR\"\n", variable);
            let trust_table = home.replace(".example/cli/settings.json", trust);
            let body = agent(&format!("{hooks_table}{trust_table}"));
            match PluginManifest::from_toml_str(&manifest(59, &body)) {
                Ok(_) => assert!(ok, "{hooks} and {trust} overlap"),
                Err(error) => {
                    assert!(!ok, "{hooks} and {trust}: {error}");
                    assert!(
                        error.to_string().contains("or one below the other"),
                        "{error}"
                    );
                }
            }
        }
    }

    // Only the default paths meet here: one variable moves both files into one directory.
    let relocated =
        format!("{HOOKS}{TRUST}").replace(".example/settings.json", ".example.json/settings.json");
    parse(28, &agent(&relocated));
}

#[test]
fn trust_declarations_are_validated() {
    let with = |from: &str, to: &str| agent(&TRUST.replace(from, to));
    let pointers = [
        "projects/{path}/trusted",
        "/projects/trusted",
        "/projects/{path}/{path}",
        "/projects//{path}/trusted",
        "/projects/{path}/0",
        "/projects/x{path}/trusted",
        "/projects/{path}/a~1b",
        "/a/b/c/d/e/f/g/{path}/h",
    ];
    for pointer in pointers {
        let body = with("/projects/{path}/trusted", pointer);
        assert!(
            PluginManifest::from_toml_str(&manifest(28, &body))
                .unwrap_err()
                .to_string()
                .contains("trust.pointer"),
            "{pointer}"
        );
    }
    for file in ["sub/.example.json", "../x.json", "/abs.json", ".."] {
        let body = with(".example.json", file);
        assert!(
            PluginManifest::from_toml_str(&manifest(28, &body))
                .unwrap_err()
                .to_string()
                .contains("trust.file"),
            "{file}"
        );
    }
    for (from, to, want) in [
        (
            "location = \"config_dir_or_home\"",
            "location = \"elsewhere\"",
            "unknown variant",
        ),
        (
            "sandbox = \"always\"",
            "sandbox = \"sometimes\"",
            "unknown variant",
        ),
        ("value = true", "value = 3", "data did not match"),
    ] {
        let error = PluginManifest::from_toml_str(&manifest(28, &with(from, to))).unwrap_err();
        assert!(error.to_string().contains(want), "{want}: {error}");
    }
    parse(28, &with("value = true", "value = \"TRUST_FOLDER\""));
    parse(28, &with("/projects/{path}/trusted", "/{path}"));
    parse(28, &with("sandbox = \"always\"", "sandbox = \"yolo_only\""));
}

#[test]
fn declaration_bounds_each_reject() {
    let hooks_with = |from: &str, to: &str| agent(&HOOKS.replace(from, to));
    let trust_with = |from: &str, to: &str| agent(&TRUST.replace(from, to));
    let with_env = |tables: &str, var: &str, dir: &str| {
        format!(
            "[[agent_integrations]]\ntool = \"example\"\ncommand = \"example\"\n\
             [agent_integrations.launch.container_env]\n{var} = \"{dir}\"\n{}",
            tables.replace("EXAMPLE_CONFIG_DIR", var)
        )
    };
    let event = |n: usize| {
        format!("[[agent_integrations.hooks.events]]\nevent = \"Stop\"\nstatus = \"idle\"\nmatcher = \"m{n}\"\n")
    };
    let long_path = format!("{}/settings.json", "d".repeat(260));
    let too_many_tools = format!(
        "waiting_tools = [{}]",
        (0..33)
            .map(|n| format!("\"t{n}\""))
            .collect::<Vec<_>>()
            .join(",")
    );
    // Without a config-dir variable the hooks directory is `/root/.example.json`.
    let home_relative = |hooks_path: &str| {
        let tables = format!("{HOOKS}{TRUST}")
            .replace("config_dir_env_var = \"EXAMPLE_CONFIG_DIR\"\n", "")
            .replace(".example/settings.json", hooks_path);
        agent(&tables)
    };
    parse(28, &home_relative(".example/settings.json"));
    let cases: Vec<(String, &str)> = vec![
        (
            home_relative(".example.json/settings.json"),
            "or one below the other",
        ),
        (
            agent(&format!(
                "{HOOKS}{}",
                TRUST.replace(".example.json", "settings.json")
            )),
            "or one below the other",
        ),
        (
            hooks_with(".example/settings.json", &long_path),
            "settings_rel_path",
        ),
        (
            agent(&format!(
                "{}{}",
                HOOKS
                    .split("[[agent_integrations.hooks.events]]")
                    .next()
                    .unwrap(),
                (0..33).map(event).collect::<String>()
            )),
            "hooks.events must hold",
        ),
        (
            hooks_with("waiting_tools = [\"AskUserQuestion\"]", &too_many_tools),
            "waiting_tools",
        ),
        (
            hooks_with(
                "waiting_tools = [\"AskUserQuestion\"]",
                &format!("waiting_tools = [\"{}\"]", "w".repeat(129)),
            ),
            "waiting_tools",
        ),
        (
            hooks_with("permission_prompt", &"m".repeat(257)),
            "matcher must be 1..=256",
        ),
        (
            trust_with("value = true", &format!("value = \"{}\"", "v".repeat(257))),
            "trust.value must be 1..=256",
        ),
        (trust_with(".example.json", ".example"), "trust.file"),
        (trust_with(".example.json", "a:b.json"), "trust.file"),
        (trust_with(".example.json", "a,b.json"), "trust.file"),
        (trust_with(".example.json", ".example.yaml"), "trust.file"),
        (
            trust_with(
                "/projects/{path}/trusted",
                &format!("/{}/{{path}}", ["s"; 8].join("/")),
            ),
            "trust.pointer",
        ),
        (
            trust_with(
                "/projects/{path}/trusted",
                &format!("/{}/{{path}}", "s".repeat(257)),
            ),
            "trust.pointer",
        ),
    ];
    for (body, want) in cases {
        match PluginManifest::from_toml_str(&manifest(28, &body)) {
            Err(error) => assert!(error.to_string().contains(want), "{want}: {error}"),
            Ok(_) => panic!("{want}: should be rejected\n{body}"),
        }
    }

    // Another file in the shared directory is fine.
    parse(
        28,
        &agent(&format!(
            "{HOOKS}{}",
            TRUST.replace(".example.json", "other.json")
        )),
    );

    // Config-directory variables: credential-shaped, reserved and undeclared names.
    for var in [
        "HOME",
        "PATH",
        "AOE_CONFIG_DIR",
        "LD_LIBRARY_DIR",
        "DYLD_FALLBACK_DIR",
        "XDG_CONFIG_HOME",
        "GITHUB_TOKEN",
        "API_KEY_DIR",
        "DB_PASSWORD",
        "CLIENT_SECRET_DIR",
        "1BAD",
        "BAD-NAME",
    ] {
        for tables in [HOOKS, TRUST] {
            let body = with_env(tables, var, "/opt/example");
            let error = PluginManifest::from_toml_str(&manifest(28, &body))
                .map(|_| ())
                .expect_err(var);
            assert!(
                error.to_string().contains("config_dir_env_var"),
                "{var}: {error}"
            );
        }
    }
    let undeclared =
        format!("[[agent_integrations]]\ntool = \"example\"\ncommand = \"example\"\n{HOOKS}");
    assert!(PluginManifest::from_toml_str(&manifest(28, &undeclared))
        .unwrap_err()
        .to_string()
        .contains("launch.container_env key"));

    // Container directories the sandbox would mount read-write.
    let too_long = format!("/{}", "d".repeat(300));
    for dir in [
        "relative/dir",
        "/",
        "/root",
        "/opt/../etc",
        "/opt/./x",
        "/opt//x",
        "/opt/x/",
        "/opt/a:b",
        "/opt/a,b",
        "/workspace",
        "/workspace/project",
        "/aoe/artifacts",
        "/tmp/aoe-hooks/x",
        "/proc/self",
        &too_long,
    ] {
        let body = with_env(HOOKS, "EXAMPLE_CONFIG_DIR", dir);
        let error = PluginManifest::from_toml_str(&manifest(28, &body))
            .map(|_| ())
            .expect_err(dir);
        assert!(
            error.to_string().contains("container_env"),
            "{dir}: {error}"
        );
    }
    for dir in ["/opt/example", "/root/.example", "/home/agent/.cfg"] {
        parse(28, &with_env(HOOKS, "EXAMPLE_CONFIG_DIR", dir));
    }
}

#[test]
fn identity_hooks_need_a_bare_executable_name() {
    let body = |command: &str, identity: bool| {
        let events = if identity {
            "[[agent_integrations.hooks.events]]\nevent = \"SessionStart\"\nidentity_field = \"session_id\"\n"
        } else {
            ""
        };
        format!(
            "[[agent_integrations]]\ntool = \"example\"\ncommand = \"{command}\"\n\
             [agent_integrations.launch.container_env]\nEXAMPLE_CONFIG_DIR = \"/opt/example\"\n\
             {HOOKS}{events}"
        )
    };
    for command in [
        "example+cli",
        "/opt/bin/example",
        "FOO=bar ex@mple",
        "ex,ample",
    ] {
        let error = PluginManifest::from_toml_str(&manifest(28, &body(command, true)))
            .map(|_| ())
            .expect_err(command);
        assert!(
            error.to_string().contains("bare name"),
            "{command}: {error}"
        );
        // Without an identity event there is no publisher guard to lose.
        parse(28, &body(command, false));
    }
    for command in [
        "example-cli",
        "example.v2 --flag",
        "PATH_HINT=x example_cli",
    ] {
        parse(28, &body(command, true));
    }
}

const ACP_CAP: &str = "capabilities = [\"acp.agent.provide\"]\n";
const ACP: &str = "[agent_integrations.acp]\n\
    id = \"example\"\n\
    aliases = [\"example-cli\"]\n\
    display_name = \"Example\"\n\
    failure_policy = \"neutral_boot\"\n\
    [agent_integrations.acp.proxy]\n\
    command = \"bin/proxy\"\n\
    protocol_version = 2\n\
    primitive_schema_version = 3\n\
    [agent_integrations.acp.adapter]\n\
    upstream_package = \"@example/acp\"\n\
    upstream_pin = \"1.2.3\"\n\
    package_dir = \"adapter\"\n\
    [agent_integrations.acp.adapter.binary]\n\
    digests = \"sha256_asset\"\n\
    [agent_integrations.acp.adapter.binary.assets]\n\
    aarch64-apple-darwin = \"example-darwin-arm64.zip\"\n\
    [agent_integrations.acp.env]\n\
    allowlist = [\"EXAMPLE_API_KEY\", \"EXAMPLE_HOME\"]\n\
    host_only = [\"EXAMPLE_HOME\"]\n\
    [agent_integrations.acp.env.defaults]\n\
    EXAMPLE_MODE = \"fast\"\n\
    [agent_integrations.acp.compat]\n\
    expected_agent_name = \"example\"\n\
    min_version = \"1.0.0\"\n\
    [agent_integrations.acp.compat.capability_min_versions]\n\
    steering = \"1.1.0\"\n\
    [[agent_integrations.acp.profile.modes]]\n\
    id = \"plan\"\n\
    approval_class = \"guarded\"\n";

fn acp_body(acp: &str) -> String {
    format!("{ACP_CAP}{}", agent(acp))
}

#[test]
fn acp_declaration_is_gated_and_round_trips() {
    let body = acp_body(ACP);
    let parsed = parse(37, &body);
    let acp = parsed.agent_integrations[0].acp.as_ref().unwrap();
    assert_eq!(acp.id, "example");
    assert_eq!(acp.profile.modes.len(), 1);
    assert_eq!(
        PluginManifest::from_toml_str(&toml::to_string(&parsed).unwrap())
            .expect("round-trips")
            .agent_integrations[0],
        parsed.agent_integrations[0]
    );

    let errors = invalid(29, &body);
    let want = "agent_integrations[0].acp requires api_version >= 37";
    assert!(errors.iter().any(|e| e.contains(want)), "{errors:?}");

    let errors = invalid(37, &agent(ACP));
    let want = "acp requires the acp.agent.provide capability";
    assert!(errors.iter().any(|e| e.contains(want)), "{errors:?}");

    let unknown = ACP.replace("display_name", "unknown_field = 1\ndisplay_name");
    let err = PluginManifest::from_toml_str(&manifest(37, &acp_body(&unknown))).unwrap_err();
    assert!(err.to_string().contains("unknown_field"), "{err}");
}

#[test]
fn acp_declaration_rejects_bad_fields() {
    let cases: [(&str, &str, &str); 43] = [
        ("id = \"example\"", "id = \"Bad Id\"", "acp.id"),
        ("id = \"example\"", "id = \"\"", "acp.id"),
        ("[\"example-cli\"]", "[\"example\"]", "aliases"),
        ("[\"example-cli\"]", "[\"a\", \"a\"]", "aliases"),
        ("display_name = \"Example\"", "display_name = \"\"", "display_name"),
        ("command = \"bin/proxy\"", "command = \"/bin/proxy\"", "proxy.command"),
        ("command = \"bin/proxy\"", "command = \"../proxy\"", "proxy.command"),
        ("command = \"bin/proxy\"", "command = \"\"", "proxy.command"),
        ("protocol_version = 2", "protocol_version = 3", "protocol_version"),
        ("primitive_schema_version = 3", "primitive_schema_version = 0", "primitive_schema_version"),
        ("primitive_schema_version = 3", "primitive_schema_version = 6", "primitive_schema_version"),
        ("upstream_pin = \"1.2.3\"", "upstream_pin = \"^1.2.3\"", "upstream_pin"),
        ("upstream_pin = \"1.2.3\"", "upstream_pin = \">=1.2\"", "upstream_pin"),
        ("package_dir = \"adapter\"", "package_dir = \"../adapter\"", "package_dir"),
        ("package_dir = \"adapter\"", "package_dir = \"/adapter\"", "package_dir"),
        ("\"example-darwin-arm64.zip\"", "\"\"", "binary.assets"),
        ("[agent_integrations.acp.adapter.binary.assets]", "[agent_integrations.acp.adapter.binary.assets]\nlinux = \"a/b\"", "binary.assets"),
        ("allowlist = [\"EXAMPLE_API_KEY\"", "allowlist = [\"EXAMPLE_*\"", "env.allowlist"),
        ("allowlist = [\"EXAMPLE_API_KEY\"", "allowlist = [\"1BAD\"", "env.allowlist"),
        ("\"@example/acp\"", "\"@example/\"", "upstream_package"),
        ("\"@example/acp\"", "\"@example\"", "upstream_package"),
        ("\"@example/acp\"", "\"@/acp\"", "upstream_package"),
        ("\"@example/acp\"", "\"@example/acp@2.1.0\"", "upstream_package"),
        ("\"@example/acp\"", "\"acp@1\"", "upstream_package"),
        ("\"@example/acp\"", "\".\"", "upstream_package"),
        ("\"@example/acp\"", "\"@example/..\"", "upstream_package"),
        ("\"@example/acp\"", "\"@example/example%acp\"", "upstream_package"),
        ("\"@example/acp\"", "\"@exa mple/acp\"", "upstream_package"),
        ("\"@example/acp\"", "\"@_example/acp\"", "upstream_package"),
        ("allowlist = [\"EXAMPLE_API_KEY\"", "allowlist = [\"NODE_OPTIONS\"", "env.allowlist"),
        ("allowlist = [\"EXAMPLE_API_KEY\"", "allowlist = [\"AOE_TOKEN\"", "env.allowlist"),
        ("allowlist = [\"EXAMPLE_API_KEY\"", "allowlist = [\"LD_PRELOAD\"", "env.allowlist"),
        ("EXAMPLE_MODE = \"fast\"", "PYTHONPATH = \"/x\"", "env.defaults"),
        ("EXAMPLE_MODE = \"fast\"", "DYLD_INSERT_LIBRARIES = \"/x\"", "env.defaults"),
        ("host_only = [\"EXAMPLE_HOME\"]", "host_only = [\"OTHER\"]", "host_only"),
        ("EXAMPLE_MODE = \"fast\"", "EXAMPLE_MODE = \"a\\u0000b\"", "env.defaults"),
        ("EXAMPLE_MODE = \"fast\"", "\"BAD-NAME\" = \"x\"", "env.defaults"),
        ("min_version = \"1.0.0\"", "min_version = \"one\"", "compat"),
        ("steering = \"1.1.0\"", "steering = \"latest\"", "compat"),
        ("steering = \"1.1.0\"", "fork = \"1.1.0\"", "capability_min_versions"),
        ("id = \"plan\"", "id = \"\"", "profile.modes"),
        ("approval_class = \"guarded\"\n", "approval_class = \"guarded\"\n[[agent_integrations.acp.profile.modes]]\nid = \"plan\"\napproval_class = \"interactive\"\n", "profile.modes"),
        ("[[agent_integrations.acp.profile.modes]]", "[agent_integrations.acp.profile]\ninitial_mode = \"build\"\n[[agent_integrations.acp.profile.modes]]", "must name a declared"),
    ];
    for (from, to, want) in cases {
        assert!(ACP.contains(from), "{from}");
        let errors = invalid(37, &acp_body(&ACP.replace(from, to)));
        assert!(
            errors.iter().any(|e| e.contains("acp") && e.contains(want)),
            "{to}: {errors:?}"
        );
    }
}

#[test]
fn acp_agent_cli_needs_api_75_and_a_bare_binary_and_allowed_env() {
    let body = |binary: &str, env: &str| {
        acp_body(&ACP.replace(
            "[agent_integrations.acp.adapter.binary]\n",
            &format!(
                "[agent_integrations.acp.adapter.agent_cli]\nbinary = \"{binary}\"\nenv = \"{env}\"\n[agent_integrations.acp.adapter.binary]\n"
            ),
        ))
    };
    let ok = body("example", "EXAMPLE_CLI_PATH");
    let parsed = parse(75, &ok);
    let adapter = parsed.agent_integrations[0].acp.as_ref().unwrap();
    assert_eq!(
        adapter
            .adapter
            .as_ref()
            .unwrap()
            .agent_cli
            .as_ref()
            .unwrap()
            .binary,
        "example"
    );
    for (api, text, want) in [
        (74, ok, "agent_cli requires api_version >= 75"),
        (
            75,
            body("bin/example", "EXAMPLE_CLI_PATH"),
            "agent_cli.binary",
        ),
        (
            75,
            body("--example", "EXAMPLE_CLI_PATH"),
            "agent_cli.binary",
        ),
        (75, body("example", "NODE_OPTIONS"), "agent_cli.env"),
        (75, body("example", "AOE_CLI_PATH"), "agent_cli.env"),
    ] {
        let errors = invalid(api, &text);
        assert!(
            errors.iter().any(|e| e.contains(want)),
            "{want}: {errors:?}"
        );
    }
}

#[test]
fn acp_structured_fork_requires_api_75() {
    let body = acp_body(&ACP.replace(
        "[agent_integrations.acp.proxy]",
        "structured_fork = true\n[agent_integrations.acp.proxy]",
    ));
    let acp = parse(75, &body).agent_integrations[0].acp.clone().unwrap();
    assert_eq!(acp.structured_fork, Some(true));
    let errors = invalid(74, &body);
    assert!(
        errors
            .iter()
            .any(|e| e.contains("structured_fork requires api_version >= 75")),
        "{errors:?}"
    );
}

#[test]
fn acp_initial_mode_requires_api_60() {
    let body = acp_body(&ACP.replace(
        "[[agent_integrations.acp.profile.modes]]",
        "[agent_integrations.acp.profile]\ninitial_mode = \"plan\"\n[[agent_integrations.acp.profile.modes]]",
    ));
    let acp = parse(60, &body).agent_integrations[0].acp.clone().unwrap();
    assert_eq!(acp.profile.initial_mode.as_deref(), Some("plan"));
    let errors = invalid(59, &body);
    let want = "acp.profile.initial_mode requires api_version >= 60";
    assert!(errors.iter().any(|e| e.contains(want)), "{errors:?}");
}

#[test]
fn acp_transcript_shared_with_cli_requires_api_75() {
    let body = acp_body(&ACP.replace(
        "[agent_integrations.acp]\n",
        "[agent_integrations.acp]\ntranscript_shared_with_cli = false\n",
    ));
    let acp = parse(75, &body).agent_integrations[0].acp.clone().unwrap();
    assert_eq!(acp.transcript_shared_with_cli, Some(false));
    let errors = invalid(74, &body);
    let want = "acp.transcript_shared_with_cli requires api_version >= 75";
    assert!(errors.iter().any(|e| e.contains(want)), "{errors:?}");
}

#[test]
fn a_capability_is_gated_on_its_version() {
    for (capability, version) in [
        ("session.transcript.provide", 47),
        ("speech.input", 74),
        ("suggestions.read", 75),
        ("suggestions.write", 75),
        ("search.provide", 75),
    ] {
        let body = format!("capabilities = [\"{capability}\"]\n");
        let errors = invalid(version - 1, &body);
        let want = format!("the {capability} capability requires api_version >= {version}");
        assert!(errors.iter().any(|e| e.contains(&want)), "{errors:?}");
        parse(version, &body);
    }
}

#[test]
fn resume_command_requires_api_72_and_one_id_placeholder() {
    let declaration = |command: &str| {
        format!(
            "[[agent_integrations]]\ntool = \"example\"\ncommand = \"example\"\n\
             [agent_integrations.launch]\nresume_command = \"{command}\"\n"
        )
    };
    let launch = parse(72, &declaration("/resume {id}")).agent_integrations[0]
        .launch
        .clone()
        .unwrap();
    assert_eq!(launch.resume_command.as_deref(), Some("/resume {id}"));

    let errors = invalid(62, &declaration("/resume {id}"));
    assert!(
        errors
            .iter()
            .any(|e| e.contains("resume_command requires api_version >= 72")),
        "{errors:?}"
    );
    let long = format!("/{} {{id}}", "a".repeat(130));
    for bad in [
        "/resume",
        "/resume {id} {id}",
        "/resume {id}; ls",
        "/resume {x}",
        " /resume {id}",
        &long,
    ] {
        let errors = invalid(72, &declaration(bad));
        assert!(
            errors.iter().any(|e| e.contains("resume_command must be")),
            "{bad}: {errors:?}"
        );
    }
}

#[test]
fn managed_argv_requires_api_72_and_strict_tokens() {
    let declaration = |table: &str| {
        format!(
            "[[agent_integrations]]\ntool = \"example\"\ncommand = \"example\"\n\
             [agent_integrations.launch.managed_argv]\n{table}\n"
        )
    };
    let valid = "value_options = [\"--model\", \"-m\"]\nselector_flags = [\"--continue\"]\n\
                 hook_disabling_unless = [{ option = \"--setting-sources\", contains = \"user\" }]";
    let argv = parse(72, &declaration(valid)).agent_integrations[0]
        .launch
        .clone()
        .unwrap()
        .managed_argv
        .unwrap();
    assert_eq!(argv.value_options, ["--model", "-m"]);
    let errors = invalid(62, &declaration(valid));
    assert!(
        errors
            .iter()
            .any(|e| e.contains("managed_argv requires api_version >= 72")),
        "{errors:?}"
    );
    let many = format!(
        "switches = [{}]",
        (0..65)
            .map(|n| format!("\"--s{n}\""))
            .collect::<Vec<_>>()
            .join(", ")
    );
    for (bad, field) in [
        ("switches = [\"--x;ls\"]", "switches"),
        ("value_options = [\"--model=x\"]", "value_options"),
        (
            "forbidden_subcommands = [\"-mcp\"]",
            "forbidden_subcommands",
        ),
        (
            "hook_disabling = [\"--bare\", \"--bare\"]",
            "hook_disabling",
        ),
        (many.as_str(), "switches"),
        (
            "switches = [\"--x\"]\nvalue_options = [\"--x\"]",
            "both a switch",
        ),
        (
            "switches = [\"--continue\"]\nselector_flags = [\"--continue\"]",
            "selector, resume or fork flag",
        ),
    ] {
        let errors = invalid(72, &declaration(bad));
        assert!(
            errors.iter().any(|e| e.contains(field)),
            "{bad}: {errors:?}"
        );
    }
    assert!(PluginManifest::from_toml_str(&manifest(72, &declaration("unknown = []"))).is_err());
}

#[test]
fn fork_requires_api_75_and_a_flag_only_template() {
    let declaration = |args: &str| {
        format!(
            "[[agent_integrations]]\ntool = \"example\"\ncommand = \"example\"\n\
             [agent_integrations.launch.managed_argv]\nswitches = [\"--verbose\"]\n\
             [agent_integrations.launch.resume]\nkind = \"flag\"\nflag = \"--resume\"\n\
             [agent_integrations.launch.capture]\nbackend = \"extension_sidecar\"\n\
             host = \"pane_scoped\"\nsandbox = \"unsupported\"\n\
             [agent_integrations.launch.fork]\nargs = \"{args}\"\n"
        )
    };
    parse(75, &declaration("--fork {parent}"));
    let preassigned = |args: &str| {
        declaration(args)
            .replace(
                "kind = \"flag\"\nflag = \"--resume\"",
                "kind = \"flag_pair\"\nexisting = \"--resume\"\nnew_session = \"--session-id\"",
            )
            .replace(
                "sandbox = \"unsupported\"",
                "sandbox = \"unsupported\"\npreassign = true",
            )
    };
    let captured = |caps: &str, body: String| {
        format!(
            "capabilities = [{caps}]\n[runtime]\nkind = \"command\"\nsystem = true\ncommand = [\"worker\"]\n\
             {body}[agent_integrations.session_id]\nmethod = \"example.session_id\"\n"
        )
    };
    let worker = "\"runtime.worker\"";
    let granted = "\"runtime.worker\", \"session.write\"";
    let minting = "--resume {parent} --fork-session --session-id {child}";
    let takeover = |body: String| body.replace("\"example\"", "\"claude\"");
    parse(75, &captured(granted, preassigned(minting)));
    parse(75, &takeover(preassigned(minting)));
    let bare =
        takeover("[[agent_integrations]]\ntool = \"example\"\ncommand = \"example\"\n".into());
    parse(74, &captured(worker, bare.clone()));
    for body in [
        declaration("--fork {parent}"),
        preassigned(minting),
        takeover(preassigned(minting)),
        bare,
    ] {
        let errors = invalid(75, &captured(worker, body));
        assert!(
            errors
                .iter()
                .any(|e| e.contains("session.write capability")),
            "{errors:?}"
        );
    }
    for body in [declaration(minting), takeover(declaration(minting))] {
        let errors = invalid(75, &captured(granted, body));
        assert!(
            errors
                .iter()
                .any(|e| e.contains("capture.preassign = true")),
            "{errors:?}"
        );
    }
    for args in ["--fork {parent}", minting] {
        let unsupported = preassigned(args).replace(
            "host = \"pane_scoped\"\nsandbox = \"unsupported\"",
            "host = \"unsupported\"\nsandbox = \"pane_scoped\"",
        );
        let errors = invalid(75, &captured(granted, unsupported));
        assert!(
            errors
                .iter()
                .any(|e| e.contains("fork requires launch.capture.host")),
            "{args}: {errors:?}"
        );
    }
    let long = format!("--{} {{parent}}", "a".repeat(130));
    for (version, args, want) in [
        (74, "--fork {parent}", "fork requires api_version >= 75"),
        (75, "", "fork.args must be"),
        (75, "--fork", "fork.args must be"),
        (75, "{parent} --fork", "fork.args must be"),
        (75, "fork {parent}", "fork.args must be"),
        (75, "--fork={parent}", "fork.args must be"),
        (75, "--fork {parent} {child}", "fork.args must be"),
        (75, "--fork {parent} --from {parent}", "fork.args must be"),
        (75, "--fork {parent} --id {other}", "fork.args must be"),
        (75, "--fork {parent} --x;ls", "fork.args must be"),
        (75, long.as_str(), "fork.args must be"),
        (75, "--verbose {parent}", "selector, resume or fork flag"),
        (75, "--fork {parent} --id {child}", "requires session_id"),
    ] {
        let errors = invalid(version, &declaration(args));
        assert!(
            errors.iter().any(|e| e.contains(want)),
            "{args}: {errors:?}"
        );
    }
    let uncaptured = "[[agent_integrations]]\ntool = \"example\"\ncommand = \"example\"\n\
                      [agent_integrations.launch.fork]\nargs = \"--fork {parent}\"\n";
    let errors = invalid(75, uncaptured);
    assert!(
        errors.iter().any(|e| e.contains("requires launch.capture")),
        "{errors:?}"
    );
}

#[test]
fn session_name_flag_and_cheap_model_require_api_52() {
    let declaration = "[[agent_integrations]]\ntool = \"example\"\ncommand = \"example\"\n\
                       [agent_integrations.launch]\noneshot_flag = \"-p\"\nmodel_flag = \"--model\"\n\
                       session_name_flag = \"--name\"\noneshot_cheap_model = \"haiku\"\n";
    let launch = parse(52, declaration).agent_integrations[0]
        .launch
        .clone()
        .unwrap();
    assert_eq!(launch.session_name_flag.as_deref(), Some("--name"));
    assert_eq!(launch.oneshot_cheap_model.as_deref(), Some("haiku"));

    for (version, declaration, want) in [
        (
            51,
            declaration.to_owned(),
            "session_name_flag requires api_version >= 52",
        ),
        (
            51,
            declaration.to_owned(),
            "oneshot_cheap_model requires api_version >= 52",
        ),
        (
            52,
            declaration.replace("model_flag = \"--model\"\n", ""),
            "oneshot_cheap_model requires model_flag and oneshot_flag",
        ),
        (
            52,
            declaration.replace("\"haiku\"", "\"-x\""),
            "oneshot_cheap_model must be one shell-safe token",
        ),
    ] {
        let errors = invalid(version, &declaration);
        assert!(
            errors.iter().any(|error| error.contains(want)),
            "{errors:?}"
        );
    }
}

#[test]
fn sandbox_mounts_are_plain_paths_and_named_seeds_from_api_54() {
    let body = |mount: &str, env: &str| {
        format!(
            "[[agent_integrations]]\ntool = \"session-agent\"\ncommand = \"session-agent\"\n\
             [agent_integrations.launch]\n{env}\n[[agent_integrations.sandbox_mounts]]\n\
             host_dir = \".agent\"\ncontainer_dir = \".agent\"\n{mount}"
        )
    };
    let env = "container_env = { AGENT_DIR = \"/root/.agent\" }";
    let valid = body(
        "config_dir_env_var = \"AGENT_DIR\"\ncopy_files = [\"a.json\", \"b.json\"]\n\
         preserve_files = [\"b.json\"]\nnative_state = [\"projects/*/mem.md\"]\n\
         home_seed_files = [{ name = \".claude.json\", seed = \"claude_onboarding\" }]\n",
        env,
    );
    assert_eq!(
        parse(55, &valid).agent_integrations[0].sandbox_mounts[0]
            .copy_files
            .len(),
        2
    );
    assert!(invalid(54, &valid)
        .iter()
        .any(|m| m.contains("sandbox_mounts requires api_version >= 55")));

    for (bad, want) in [
        ("copy_files = [\"../a\"]\n", "copy_files entry"),
        ("copy_files = [\"/etc/a\"]\n", "copy_files entry"),
        ("copy_dirs = [\"skills/*\"]\n", "copy_dirs entry"),
        ("native_state = [\"a/**\"]\n", "native_state entry"),
        (
            "copy_files = [\"a\"]\npreserve_files = [\"b\"]\n",
            "preserve_files must be a subset of copy_files",
        ),
        ("copy_files = [\".credentia\u{17f}.json\"]\n", "must be ASCII"),
        (
            "copy_files = [\"a\"]\nfollow_imports_in = [\"b\"]\n",
            "follow_imports_in entries must be in copy_files and not in preserve_files",
        ),
        (
            "copy_files = [\"a\"]\npreserve_files = [\"a\"]\nfollow_imports_in = [\"a\"]\n",
            "follow_imports_in entries must be in copy_files and not in preserve_files",
        ),
        (
            "copy_files = [\"rules/main.md\"]\ncopy_dirs = [\"rules\"]\n",
            "copy_files entries must not equal or sit under a copy_dirs entry",
        ),
        (
            "host_process_markers = [\"a/.in_use\"]\n",
            "host_process_markers entries must be a single file name",
        ),
        (
            "config_dir_env_var = \"AGENT_DIR\"\n",
            "config_dir_env_var must name a launch.container_env key whose value is /root/<container_dir>",
        ),
        (
            "home_seed_files = [{ name = \".gitconfig\", seed = \"github_credential_gitconfig\" }]\n",
            "home_seed_files[0].name must be unique and the seed's own file name",
        ),
        (
            "home_seed_files = [{ name = \"x/.claude.json\", seed = \"claude_onboarding\" }]\n",
            "home_seed_files[0].name must be unique and the seed's own file name",
        ),
    ] {
        let wrong_env = body(bad, "container_env = { AGENT_DIR = \"/root/.other\" }");
        let manifest = if bad.contains("config_dir_env_var") {
            wrong_env
        } else {
            body(bad, env)
        };
        let errors = invalid(55, &manifest);
        assert!(
            errors.iter().any(|error| error.contains(want)),
            "{bad}: {errors:?}"
        );
    }
}

#[test]
fn either_generation_yolo_requires_api_76_and_flat_arms() {
    let body = "[[agent_integrations]]\ntool = \"opencode\"\ncommand = \"opencode\"\n\
                [agent_integrations.launch]\noneshot_flag = \"run\"\n\
                [agent_integrations.launch.yolo]\nkind = \"either_generation\"\n\
                legacy_help_flag = \"--fork\"\n\
                [agent_integrations.launch.yolo.legacy]\nkind = \"env\"\nkey = \"PERM\"\nvalue = \"1\"\n\
                [agent_integrations.launch.yolo.current]\nkind = \"flag\"\nflag = \"--auto\"\n";
    let manifest = parse(76, body);
    let launch = manifest.agent_integrations[0].launch.as_ref().unwrap();
    assert!(matches!(
        launch.yolo,
        Some(aoe_plugin_api::agent_integration::AgentYoloDeclaration::EitherGeneration { .. })
    ));
    assert_eq!(
        launch
            .yolo
            .as_ref()
            .and_then(|yolo| yolo.legacy_help_flag()),
        Some("--fork")
    );
    assert_eq!(launch.oneshot_flag.as_deref(), Some("run"));
    assert!(invalid(75, body)
        .iter()
        .any(|m| m.contains("either_generation requires api_version >= 76")));
    let nested = body.replace(
        "kind = \"flag\"\nflag = \"--auto\"",
        "kind = \"either_generation\"\n[agent_integrations.launch.yolo.current.legacy]\nkind = \"flag\"\nflag = \"-a\"\n[agent_integrations.launch.yolo.current.current]\nkind = \"flag\"\nflag = \"--auto\"",
    );
    assert!(invalid(76, &nested)
        .iter()
        .any(|m| m.contains("launch.yolo is invalid")));
    let bad_marker = body.replace(
        "legacy_help_flag = \"--fork\"",
        "legacy_help_flag = \"fork\"",
    );
    assert!(invalid(76, &bad_marker)
        .iter()
        .any(|m| m.contains("launch.yolo is invalid")));
    let bad_subcommand = body.replace("oneshot_flag = \"run\"", "oneshot_flag = \"run -x\"");
    assert!(invalid(76, &bad_subcommand)
        .iter()
        .any(|m| m.contains("oneshot_flag")));
}
