import { DEFAULT_AGENT_PROFILE, type AgentProfile } from "../agentProfile";

export function makeAgentProfile(over: Partial<AgentProfile> = {}): AgentProfile {
  return { ...DEFAULT_AGENT_PROFILE, ...over };
}

// The Rust test `serialized_profile_values_match_the_web_fixtures` in src/acp/agent_profiles.rs pins these values.
export const CLAUDE_PROFILE = makeAgentProfile({
  key: "claude",
  parent_meta_namespaces: ["claudeCode"],
  clear_aliases: ["/clear"],
  compact_aliases: ["/compact"],
  supports_wakeup_tools: true,
  emits_heartbeat_keepalives: true,
  supports_subagents: true,
  todos: true,
  skills: true,
  legacy_mode_fallback: true,
  mcp_title_separator: ": ",
  special_titles: {
    skill_names: ["skill", "claude-skill"],
    workflow_names: ["Workflow"],
  },
  memory_path_regex: "/\\.claude/projects/[^/]+/memory/.*\\.md$",
  mobile_monitor_only: true,
  use_agent_wording: false,
  sign_in: { command: "claude auth login", api_key_env: "ANTHROPIC_API_KEY", sandbox_command: null },
  startup_error_hints: ["native binary failed to launch", "exists but failed to launch"].map((match) => ({
    match,
    title: "Claude Code's native binary couldn't launch",
    body: "Reinstalling the connector won't help. Likely causes: an architecture mismatch, a container image missing the dynamic loader, or host node_modules bind-mounted into a container of a different arch.",
    docs_url: "https://agent-of-empires.com/docs/structured-view/troubleshooting/#native-binary-launch-failure",
  })),
});

export const CODEX_PROFILE = makeAgentProfile({
  key: "codex",
  sign_in: { command: "codex login", api_key_env: "OPENAI_API_KEY", sandbox_command: "codex login --device-auth" },
  clear_aliases: ["/new"],
  supports_subagents: true,
  card_aliases: {
    execute: ["shell", "bash"],
    edit: ["apply_patch"],
    read: ["view_file", "read_file", "read"],
  },
});

export const OPENCODE_PROFILE = makeAgentProfile({
  key: "opencode",
  clear_aliases: ["/new"],
  todos: true,
  subagent_tool_names: ["task"],
  card_aliases: {
    execute: ["bash"],
    read: ["read"],
    edit: ["edit", "write"],
    search: ["grep", "glob"],
    fetch: ["webfetch"],
  },
});

/** An agent no code names: every wording, sign-in and hint on it comes from this declaration. */
export const FAKE_AGENT_PROFILE = makeAgentProfile({
  key: "fake-agent",
  sign_in: { command: "fake-agent login", api_key_env: "FAKE_AGENT_KEY", sandbox_command: null },
  startup_error_hints: [
    {
      match: "FAKE AGENT EXPLODED",
      title: "The fake agent exploded",
      body: "Defuse it.",
      docs_url: "https://example.com/defuse",
    },
  ],
});

const BY_KEY: Record<string, AgentProfile> = {
  claude: CLAUDE_PROFILE,
  codex: CODEX_PROFILE,
  opencode: OPENCODE_PROFILE,
};

/** Test stand-in for the daemon's per-agent profile; unknown keys get the default. */
export function profileFor(key: string | null | undefined): AgentProfile {
  return (key && BY_KEY[key]) || DEFAULT_AGENT_PROFILE;
}
