import { describe, expect, it } from "vitest";
import { agentIntegrationDetails, displayAgentText } from "../agentIntegrationDetails";

describe("agentIntegrationDetails", () => {
  it("shows a profile change on an otherwise identical integration", () => {
    const base = { tool: "agent", replies: false };
    const before = agentIntegrationDetails(base);
    const after = agentIntegrationDetails({
      ...base,
      profile: {
        skills: true,
        card_aliases: { read: ["Open"] },
        special_titles: { workflow_names: ["Flow"] },
        mcp_title_separator: ": ",
        memory_path_regex: "memory/[a-z]+$",
        free_text_options: { selected: ">", labels: ["No, and tell me", 'Say "stop"'] },
        sign_in: { command: "tool login", api_key_env: "TOOL_KEY", sandbox_command: "tool login --device" },
        startup_error_hints: [{ match: "exploded", title: "t", body: "b", docs_url: "https://e.com/x" }],
        use_agent_wording: false,
        clear_aliases: ["/reset"],
        yolo_mode_id: "bypass",
        startup_banner: { gate: "helper cli", lines: ["^\\s*[|]", "tips, news"] },
      },
    });
    expect(after).toEqual([
      "profile: skills",
      "profile read cards: Open",
      "profile workflow titles: Flow",
      'profile mcp title separator: ": "',
      "profile memory path regex (runs in the browser): memory/[a-z]+$",
      'profile free-text options (highlighted by ">"): "No, and tell me", "Say \\"stop\\""',
      "profile sign-in command shown to the user: tool login (sandboxed: tool login --device)",
      "profile sign-in API key variable: TOOL_KEY",
      'profile startup error hint on "exploded": shows "t" with body "b", links to https://e.com/x',
      "profile use agent wording: off",
      'profile startup banner lines dropped before auto-naming (when the text matches "helper cli"): "^\\\\s*[|]", "tips, news"',
      "profile execution (applies only to a featured or core plugin): clear aliases /reset; YOLO mode id bypass",
      "native replies: no",
    ]);
    expect(before).toEqual(["native replies: no"]);
  });

  it("discloses launch, detection and fallback behavior safely", () => {
    expect(
      agentIntegrationDetails(
        {
          tool: "agent",
          provider_versions: ["^1.0"],
          replies: false,
          launch: {
            aliases: ["alias"],
            oneshot_flag: "-p",
            oneshot_flag_takes_prompt: true,
            instruction_flag: "--prompt={}",
            model_flag: "--model",
            session_name_flag: "--name",
            oneshot_cheap_model: "haiku",
            resume_command: "/resume {id}",
            fork: { args: "--fork {parent}" },
            managed_argv: {
              switches: ["--verbose"],
              selector_flags: ["--continue"],
              hook_disabling: ["--bare"],
              hook_disabling_unless: [{ option: "--setting-sources", contains: "user" }],
            },
            yolo: { kind: "env", key: "AUTO", value: "1" },
            container_env: { HOME_DIR: "/tmp\u001b[2J" },
            env: { ID_FILE: "{instance_dir}/session_id" },
            install_hint: "install \u202enow",
            host_only: true,
            send_keys_enter_delay_ms: 150,
            resume: { kind: "flag_pair", existing: "--continue", new_session: "--new" },
            capture: { backend: "omp", host: "pane_scoped", sandbox: "unsupported" },
          },
          detection: { mode: "native_only" },
          reply_fallback: {
            allow: [{ kind: "literal", value: "y" }],
            deny: [{ kind: "named", value: "Escape" }],
            allow_always: [{ kind: "named", value: "Enter" }],
          },
        },
        "/tmp/aoe-hooks",
      ),
    ).toEqual([
      "launch flags: oneshot -p; instruction --prompt={}; model --model; session name --name; cheap model haiku; resume command /resume {id}; oneshot flag takes the prompt; yolo AUTO=1",
      "enter delay: 150 ms",
      "sandbox environment: HOME_DIR=/tmp\\u{1b}[2J",
      'launch environment: ID_FILE="{instance_dir}/session_id"',
      "aliases: alias",
      "fork: --fork {parent}",
      "managed switches: --verbose",
      "Session selectors, which pick the conversation instead of AoE: --continue",
      "Disables AoE session hooks: --bare, --setting-sources without user",
      "resume: flags --continue / --new",
      "capture: omp (deprecated) (host pane_scoped, sandbox unsupported)",
      "host only",
      "install: install \\u{202e}now",
      "detection: native_only",
      "provider versions: ^1.0",
      "native replies: no",
      'reply fallback: allow ["y"], deny [Escape], allow always [Enter]',
    ]);
    expect(displayAgentText("a\u202eb\u001b")).toBe("a\\u{202e}b\\u{1b}");
  });

  it("discloses declared startup-turn tables", () => {
    expect(
      agentIntegrationDetails({
        tool: "agent",
        launch: {
          startup_turns: {
            value_options: ["--model"],
            optional_value_options: ["--plan"],
            switches: ["--yolo"],
          },
        },
      }),
    ).toEqual([
      "startup turns: value options: --model; optional value options: --plan; switches: --yolo",
      "native replies: no",
    ]);
    expect(agentIntegrationDetails({ tool: "agent", launch: { startup_turns: {} } })[0]).toBe(
      "startup turns: positional words are turns",
    );
  });

  it("keeps one launch environment entry from reading as two", () => {
    const envLine = (env: Record<string, string>) =>
      agentIntegrationDetails({ tool: "agent", launch: { env } }).find((line) =>
        line.startsWith("launch environment:"),
      );
    // Unquoted, this value renders exactly as the two-entry declaration below.
    expect(envLine({ FIRST: "one, SECOND=two" })).toBe('launch environment: FIRST="one, SECOND=two"');
    expect(envLine({ FIRST: "one", SECOND: "two" })).toBe('launch environment: FIRST="one", SECOND="two"');
    // A quote or backslash in the value is escaped, or it ends the quoting early.
    expect(envLine({ FIRST: 'a", SECOND="b' })).toBe('launch environment: FIRST="a\\", SECOND=\\"b"');
    expect(envLine({ FIRST: "a\\" })).toBe('launch environment: FIRST="a\\\\"');
  });

  it("discloses each declared sandbox mount", () => {
    expect(
      agentIntegrationDetails({
        tool: "agent",
        sandbox_mounts: [
          {
            host_dir: ".agent",
            container_dir: ".agent",
            copy_files: ["settings.json", "hooks.json"],
            copy_dirs: ["skills\u001b"],
            preserve_files: ["settings.json"],
            follow_imports_in: ["CLAUDE.md"],
            home_seed_files: [{ name: ".claude.json", seed: "claude_onboarding" }],
          },
          { host_dir: ".bare", container_dir: ".bare" },
        ],
      }),
    ).toEqual([
      "native replies: no",
      "sandbox mount: copies ~/.agent into the sandbox at /root/.agent (refreshed each launch: hooks.json; seeded when absent: skills\\u{1b}; kept once present: settings.json; imports followed in: CLAUDE.md; home files: .claude.json); new stores are also seeded from the bundled agent defaults",
      "sandbox mount: copies ~/.bare into the sandbox at /root/.bare; new stores are also seeded from the bundled agent defaults",
    ]);
  });

  it("discloses declared pane rules", () => {
    expect(
      agentIntegrationDetails({
        tool: "agent",
        detection: {
          mode: "native_or_pane",
          pane: [
            { status: "running", contains: "Working" },
            { status: "waiting", regex: "^proceed\\?" },
            { status: "running", regex: "a\u202eb" },
            {
              id: "menu_open",
              status: "waiting",
              visible: true,
              region: "after(menu)",
              not: [{ any: [{ contains_any: "esc" }] }],
              hook: { status: "idle", max_age_secs: 30 },
            },
            {
              id: "titled",
              status: "running",
              visible: true,
              region: "whole_recent",
              not: [{ any: [{ region: "osc_title", contains: "busy" }] }],
            },
          ],
          input_box: { prompt: "^>", chrome: ["^hint"], status_suffix: "hidden", status_footer: "mode\\nlist" },
          markers: { menu: { contains: "pick", wrap: 2 } },
        },
      }),
    ).toEqual([
      "detection: native_or_pane",
      'pane rule: running when it matches contains "Working"',
      "pane rule: waiting when it matches regex ^proceed\\?",
      "pane rule: running when it matches regex a\\u{202e}b",
      "pane rule menu_open: waiting, shown at once and without checking whether the agent exited to a shell while on screen, when:",
      "  region after(menu)",
      "  none of:",
      "    - any of:",
      '        - contains any of "esc"',
      "  hook says idle, at most 30s old",
      "pane rule titled: running when:",
      "  region whole_recent",
      "  none of:",
      "    - any of:",
      "        - region osc_title",
      '          contains all of "busy"',
      "pane input box: prompt regex ^>",
      "pane input box skips: regex ^hint",
      "pane input box status suffix: regex hidden",
      "pane input box status footer: regex mode\\nlist",
      'pane marker menu: contains all of "pick", joining up to 2 lines',
      "native replies: no",
    ]);
  });

  it("discloses alternative launch variants", () => {
    expect(
      agentIntegrationDetails(
        {
          tool: "agent",
          launch: { yolo: { kind: "flag", flag: "--yes" }, resume: { kind: "flag", flag: "--resume" } },
        },
        "/tmp/aoe-hooks",
      ),
    ).toEqual([
      "launch flags: yolo --yes",
      "resume: flag --resume",
      "sandbox report mount eligibility unavailable",
      "native replies: no",
    ]);
    expect(
      agentIntegrationDetails(
        {
          tool: "agent",
          replies: true,
          launch: { yolo: { kind: "always" }, resume: { kind: "subcommand", command: "resume" } },
        },
        "/tmp/aoe-hooks",
      ),
    ).toEqual([
      "launch flags: yolo always",
      "resume: subcommand resume",
      "sandbox report mount eligibility unavailable",
      "native replies: yes",
    ]);
    expect(
      agentIntegrationDetails(
        {
          tool: "agent",
          launch: {
            yolo: {
              kind: "either_generation",
              legacy: { kind: "env", key: "OPENCODE_PERMISSION", value: '{"*":"allow"}' },
              current: { kind: "flag", flag: "--auto" },
            },
          },
        },
        "/tmp/aoe-hooks",
      ),
    ).toEqual([
      'launch flags: yolo OPENCODE_PERMISSION={"*":"allow"} (old) / --auto (new)',
      "sandbox report mount eligibility unavailable",
      "native replies: no",
    ]);
  });
  it("discloses the ACP declaration with host-only keys marked and text escaped", () => {
    expect(
      agentIntegrationDetails({
        tool: "agent",
        acp: {
          id: "agent-acp",
          display_name: "Agent\u202e",
          proxy: { command: "bin/proxy" },
          adapter: {
            upstream_package: "@acme/agent-acp",
            upstream_pin: "2.1.0",
            package_dir: "adapter",
            agent_cli: { binary: "agent", env: "AGENT_BIN" },
            binary: { assets: { "aarch64-apple-darwin": "agent-darwin" }, digests: "sha256_asset" },
          },
          adapter_args: ["agent", "stdio", "a b", "it's", "x\u001by"],
          env: { allowlist: ["KEY", "HOME_DIR"], host_only: ["HOME_DIR"], defaults: { REGION: "eu" } },
          compat: {
            expected_agent_name: "@acme/agent-acp",
            min_version: "2.0.0",
            capability_min_versions: { steering: "2.1.0" },
          },
          profile: { modes: [{ id: "auto", approval_class: "unattended" }], initial_mode: "auto" },
          failure_policy: "refuse",
        },
      }),
    ).toEqual([
      "native replies: no",
      "Provides ACP agent agent-acp (Agent\\u{202e}) through proxy bin/proxy",
      "ACP adapter arguments: agent stdio 'a b' 'it'\\''s' 'x\\u{1b}y'",
      "ACP adapter: @acme/agent-acp@2.1.0",
      "ACP adapter directory: adapter; its package.json and package-lock.json are part of this approval",
      "ACP agent CLI: agent (Agent\\u{202e}), passed to the adapter in AGENT_BIN",
      "ACP adapter binaries: aarch64-apple-darwin = agent-darwin; digests from sha256 asset",
      "ACP env forwarded: KEY, HOME_DIR (host only)",
      "ACP env defaults: REGION=eu",
      "ACP compat: name @acme/agent-acp; min version 2.0.0; steering from 2.1.0",
      "ACP modes: auto (unattended)",
      "ACP initial mode: auto",
      "ACP failure policy: refuse the session",
    ]);
  });

  it.each([
    [true, ["ACP Structured view fork: yes"]],
    [false, ["ACP Structured view fork: no"]],
    [undefined, []],
  ])("discloses the ACP structured fork declaration %s", (structured_fork, expected) => {
    const lines = agentIntegrationDetails({
      tool: "agent",
      acp: {
        id: "min",
        display_name: "Min",
        proxy: { command: "bin/p" },
        failure_policy: "refuse",
        structured_fork,
      },
    });
    expect(lines.filter((line) => line.startsWith("ACP Structured view fork"))).toEqual(expected);
  });

  it("omits absent ACP sections and an empty launch table", () => {
    expect(
      agentIntegrationDetails({
        tool: "agent",
        launch: { container_env: {} },
        acp: {
          id: "min",
          aliases: ["min-cli", "m"],
          display_name: "Min",
          proxy: { command: "bin/p" },
          compat: { capability_min_versions: { steering: "1.2.0" } },
          failure_policy: "neutral_boot",
        },
      }),
    ).toEqual([
      "native replies: no",
      "Provides ACP agent min (Min) through proxy bin/p",
      "ACP aliases: min-cli, m",
      "ACP compat: steering from 1.2.0",
      "ACP failure policy: start on the neutral boot",
    ]);
  });
});
