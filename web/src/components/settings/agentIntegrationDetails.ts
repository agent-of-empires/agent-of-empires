import type {
  PluginAgentIntegration,
  PluginAgentPaneMatcher,
  PluginAgentPaneRule,
  PluginAgentProfile,
  PluginAgentYolo,
} from "../../lib/api";

const DANGEROUS = /[\p{Cc}\p{Cf}]/u;

export function displayAgentText(value: string): string {
  let out = "";
  for (const character of value) {
    out += DANGEROUS.test(character) ? `\\u{${character.codePointAt(0)!.toString(16)}}` : character;
  }
  return out;
}

function patternList(patterns: string | string[] | undefined): string[] {
  return typeof patterns === "string" ? [patterns] : (patterns ?? []);
}

function quotedPatterns(patterns: string | string[] | undefined): string {
  return patternList(patterns)
    .map((text) => JSON.stringify(displayAgentText(text)))
    .join(", ");
}

/** What one pane rule or clause requires, all of it, one condition a line. */
function paneConditions(node: PluginAgentPaneMatcher & Pick<PluginAgentPaneRule, "hook">): string[] {
  const lines: string[] = [];
  if (node.region !== undefined) lines.push(`region ${displayAgentText(node.region)}`);
  if (node.contains?.length) lines.push(`contains all of ${quotedPatterns(node.contains)}`);
  if (node.contains_any?.length) lines.push(`contains any of ${quotedPatterns(node.contains_any)}`);
  for (const key of ["regex", "line_regex"] as const) {
    for (const pattern of patternList(node[key])) lines.push(`${key} ${displayAgentText(pattern)}`);
  }
  if (node.min_lines !== undefined) lines.push(`each line_regex on at least ${node.min_lines} lines`);
  for (const [label, clauses] of [
    ["any of", node.any],
    ["all of", node.all],
    ["none of", node.not],
  ] as const) {
    if (!clauses?.length) continue;
    lines.push(`${label}:`);
    for (const clause of clauses) {
      lines.push(...paneConditions(clause).map((line, i) => `${i === 0 ? "  - " : "    "}${line}`));
    }
  }
  if (node.hook) {
    // A `running` write never counts past 900 seconds.
    const { status, max_age_secs } = node.hook;
    const maxAge = status === "running" ? Math.min(max_age_secs ?? 900, 900) : max_age_secs;
    const age = maxAge === undefined ? "" : `, at most ${maxAge}s old`;
    lines.push(`hook says ${node.hook.status}${age}`);
  }
  return lines;
}

function readsTitle(node: PluginAgentPaneMatcher): boolean {
  return node.region === "osc_title" || [node.any, node.all, node.not].some((clauses) => clauses?.some(readsTitle));
}

function paneRuleDetails(rule: PluginAgentPaneRule): string[] {
  const status = rule.status ?? "keeps the last status";
  const { status: _, contains, regex, ...rest } = rule;
  if (Object.keys(rest).length === 0) {
    if (typeof contains === "string" && regex === undefined) {
      return [`pane rule: ${status} when it matches contains ${quotedPatterns(contains)}`];
    }
    if (typeof regex === "string" && contains === undefined) {
      return [`pane rule: ${status} when it matches regex ${displayAgentText(regex)}`];
    }
  }
  const id = rule.id === undefined ? "" : ` ${displayAgentText(rule.id)}`;
  const conditions = paneConditions(rule);
  // A rule with only a hook reads no screen.
  if (rule.region === undefined && !(rule.hook && conditions.length === 1)) conditions.unshift("region whole capture");
  let visible = "";
  // A title can outlive its agent, so a rule that reads it is never shown at once.
  const shown = rule.visible && !readsTitle(rule);
  if (shown && rule.status === "waiting") {
    visible = ", shown at once and without checking whether the agent exited to a shell while on screen,";
  } else if (shown && rule.status !== undefined) {
    visible = ", shown at once while on screen,";
  }
  return [`pane rule${id}: ${status}${visible} when:`, ...conditions.map((line) => `  ${line}`)];
}

/**
 * A declared environment value as the consent prompt shows it: escaped like `displayAgentText`,
 * then quoted, with the quote and backslash escaped too. Unquoted, one entry whose value holds
 * `, KEY=` renders exactly as two entries would, and this prompt is the only place the user sees
 * what they are approving.
 */
function displayEnvValue(value: string): string {
  let out = '"';
  for (const character of value) {
    out += character === '"' || character === "\\" ? `\\${character}` : displayAgentText(character);
  }
  return `${out}"`;
}

/** Single-quotes an argv element unless it is plain ASCII, so `["a b"]` and `["a", "b"]` differ. */
const displayArg = (arg: string): string =>
  /^[A-Za-z0-9\-_./:=@+,%]+$/.test(arg) ? arg : `'${arg.replace(/'/g, "'\\''")}'`;

const PROFILE_FLAGS: [keyof PluginAgentProfile, string][] = [
  ["supports_exit_plan_mode", "exit plan mode"],
  ["supports_wakeup_tools", "wakeup tools"],
  ["emits_heartbeat_keepalives", "heartbeat keepalives"],
  ["supports_subagents", "subagents"],
  ["todos", "todos"],
  ["skills", "skills"],
  ["mobile_monitor_only", "mobile monitor only"],
];
const CARD_KINDS = ["execute", "read", "edit", "delete", "search", "fetch", "think"] as const;
const TITLE_KINDS = ["skill", "workflow"] as const;

// Quoted, so a value holding ", " cannot read as two.
const quotedList = (values: string[]) => values.map((value) => JSON.stringify(value)).join(", ");

function profileDetails(profile: PluginAgentProfile): string[] {
  const flags = PROFILE_FLAGS.filter(([key]) => profile[key]).map(([, label]) => label);
  const details = [`profile: ${flags.length > 0 ? flags.join(", ") : "no capabilities"}`];
  const lists: [string, string[] | undefined][] = [
    ["parent meta namespaces", profile.parent_meta_namespaces],
    ["subagent tools", profile.subagent_tool_names],
    ["mcp prefixes", profile.mcp_prefixes],
    ...CARD_KINDS.map((kind): [string, string[] | undefined] => [`${kind} cards`, profile.card_aliases?.[kind]]),
    ...TITLE_KINDS.map((kind): [string, string[] | undefined] => [
      `${kind} titles`,
      profile.special_titles?.[`${kind}_names`],
    ]),
  ];
  for (const [label, values] of lists) {
    if (values?.length) details.push(`profile ${label}: ${values.join(", ")}`);
  }
  if (profile.mcp_title_separator) {
    details.push(`profile mcp title separator: ${JSON.stringify(profile.mcp_title_separator)}`);
  }
  if (profile.memory_path_regex) {
    details.push(`profile memory path regex (runs in the browser): ${profile.memory_path_regex}`);
  }
  if (profile.free_text_options) {
    const { selected, labels } = profile.free_text_options;
    details.push(`profile free-text options (highlighted by ${JSON.stringify(selected)}): ${quotedList(labels)}`);
  }
  if (profile.sign_in) {
    const { command, api_key_env, sandbox_command } = profile.sign_in;
    const sandboxed = sandbox_command ? ` (sandboxed: ${displayAgentText(sandbox_command)})` : "";
    details.push(`profile sign-in command shown to the user: ${displayAgentText(command)}${sandboxed}`);
    details.push(`profile sign-in API key variable: ${displayAgentText(api_key_env)}`);
  }
  for (const hint of profile.startup_error_hints ?? []) {
    const docs = hint.docs_url ? `, links to ${displayAgentText(hint.docs_url)}` : "";
    details.push(
      `profile startup error hint on ${JSON.stringify(hint.match)}: shows ${JSON.stringify(hint.title)} with body ${JSON.stringify(hint.body)}${docs}`,
    );
  }
  if (profile.use_agent_wording != null) {
    details.push(`profile use agent wording: ${profile.use_agent_wording ? "on" : "off"}`);
  }
  if (profile.startup_banner) {
    const { gate, lines } = profile.startup_banner;
    const when = gate != null ? ` (when the text matches ${JSON.stringify(gate)})` : "";
    details.push(`profile startup banner lines dropped before auto-naming${when}: ${quotedList(lines)}`);
  }
  const onOff = (on: boolean) => (on ? "on" : "off");
  const execution = [
    profile.clear_aliases?.length ? `clear aliases ${profile.clear_aliases.join(", ")}` : null,
    profile.compact_aliases?.length ? `compact aliases ${profile.compact_aliases.join(", ")}` : null,
    profile.clear_requires_driven_reset != null ? `driven reset ${onOff(profile.clear_requires_driven_reset)}` : null,
    profile.yolo_mode_id != null ? `YOLO mode id ${displayAgentText(profile.yolo_mode_id)}` : null,
    profile.legacy_mode_fallback != null ? `legacy mode fallback ${onOff(profile.legacy_mode_fallback)}` : null,
  ].filter((part) => part !== null);
  if (execution.length > 0) {
    details.push(`profile execution (applies only to a featured or core plugin): ${execution.join("; ")}`);
  }
  return details;
}

function formatYolo(yolo: PluginAgentYolo): string {
  switch (yolo.kind) {
    case "flag":
      return yolo.flag;
    case "env":
      return `${yolo.key}=${yolo.value}`;
    case "always":
      return "always";
    case "either_generation":
      return `${formatYolo(yolo.legacy)} (old) / ${formatYolo(yolo.current)} (new)`;
  }
}

/** Disclosure lines for one declaration. `sandboxReportDir` is the container
 *  path the daemon reads a sandboxed provider's reports from, so the text here
 *  cannot drift from where the host actually looks. */
export function agentIntegrationDetails(
  agent: PluginAgentIntegration,
  sandboxReportDir = "",
  reportEligibility?: boolean,
): string[] {
  const details: string[] = [];
  const launch = agent.launch;
  if (launch) {
    const flags: string[] = [];
    if (launch.oneshot_flag) flags.push(`oneshot ${launch.oneshot_flag}`);
    if (launch.instruction_flag) flags.push(`instruction ${launch.instruction_flag}`);
    if (launch.model_flag) flags.push(`model ${launch.model_flag}`);
    if (launch.session_name_flag) flags.push(`session name ${launch.session_name_flag}`);
    if (launch.oneshot_cheap_model) flags.push(`cheap model ${launch.oneshot_cheap_model}`);
    if (launch.resume_command) flags.push(`resume command ${launch.resume_command}`);
    if (launch.oneshot_flag_takes_prompt) flags.push("oneshot flag takes the prompt");
    if (launch.yolo) flags.push(`yolo ${formatYolo(launch.yolo)}`);
    if (flags.length > 0) details.push(`launch flags: ${flags.join("; ")}`);
    if (launch.send_keys_enter_delay_ms !== undefined) {
      details.push(`enter delay: ${launch.send_keys_enter_delay_ms} ms`);
    }
    const env = Object.entries(launch.container_env ?? {});
    if (env.length > 0) details.push(`sandbox environment: ${env.map(([key, value]) => `${key}=${value}`).join(", ")}`);
    const launchEnv = Object.entries(launch.env ?? {});
    if (launchEnv.length > 0)
      details.push(
        `launch environment: ${launchEnv.map(([key, value]) => `${key}=${displayEnvValue(value)}`).join(", ")}`,
      );
    if (launch.aliases?.length) details.push(`aliases: ${launch.aliases.join(", ")}`);
    if (launch.fork) details.push(`fork: ${launch.fork.args}`);
    const argv = launch.managed_argv;
    if (argv) {
      for (const [label, list] of [
        ["managed value options", argv.value_options],
        ["managed switches", argv.switches],
        ["managed refused subcommands", argv.forbidden_subcommands],
        ["Session selectors, which pick the conversation instead of AoE", argv.selector_flags],
      ] as const) {
        if (list?.length) details.push(`${label}: ${list.join(", ")}`);
      }
      const disabling = [
        ...(argv.hook_disabling ?? []),
        ...(argv.hook_disabling_unless ?? []).map((rule) => `${rule.option} without ${rule.contains}`),
      ];
      if (disabling.length > 0) details.push(`Disables AoE session hooks: ${disabling.join(", ")}`);
    }
    if (launch.resume) {
      const resume =
        launch.resume.kind === "flag"
          ? `flag ${launch.resume.flag}`
          : launch.resume.kind === "subcommand"
            ? `subcommand ${launch.resume.command}`
            : `flags ${launch.resume.existing} / ${launch.resume.new_session}`;
      details.push(`resume: ${resume}`);
    }
    if (launch.startup_turns) {
      const turns = launch.startup_turns;
      const tables: string[] = [];
      for (const [label, list] of [
        ["value options", turns.value_options],
        ["optional value options", turns.optional_value_options],
        ["switches", turns.switches],
      ] as const) {
        if (list?.length) tables.push(`${label}: ${list.map(displayAgentText).join(", ")}`);
      }
      details.push(
        tables.length > 0 ? `startup turns: ${tables.join("; ")}` : "startup turns: positional words are turns",
      );
    }
    if (launch.capture) {
      const deprecated = launch.capture.backend === "omp" ? " (deprecated)" : "";
      details.push(
        `capture: ${launch.capture.backend}${deprecated} (host ${launch.capture.host}, sandbox ${launch.capture.sandbox})`,
      );
    }
    if (launch.host_only) details.push("host only");
    if (launch.install_hint) details.push(`install: ${launch.install_hint}`);
  }
  if (agent.detection) details.push(`detection: ${agent.detection.mode}`);
  // A rule can pin a status, so approval lists every rule and not a count.
  for (const rule of agent.detection?.pane ?? []) details.push(...paneRuleDetails(rule));
  const inputBox = agent.detection?.input_box;
  if (inputBox) {
    details.push(`pane input box: prompt regex ${displayAgentText(inputBox.prompt)}`);
    for (const chrome of inputBox.chrome ?? []) {
      details.push(`pane input box skips: regex ${displayAgentText(chrome)}`);
    }
    if (inputBox.status_suffix !== undefined) {
      details.push(`pane input box status suffix: regex ${displayAgentText(inputBox.status_suffix)}`);
    }
    if (inputBox.status_footer !== undefined) {
      details.push(`pane input box status footer: regex ${displayAgentText(inputBox.status_footer)}`);
    }
  }
  for (const [name, marker] of Object.entries(agent.detection?.markers ?? {})) {
    const parts: string[] = [];
    if (marker.contains?.length) parts.push(`contains all of ${quotedPatterns(marker.contains)}`);
    if (marker.line_regex?.length) parts.push(`line_regex any of ${quotedPatterns(marker.line_regex)}`);
    if (marker.wrap !== undefined) parts.push(`joining up to ${marker.wrap} lines`);
    details.push(`pane marker ${displayAgentText(name)}: ${parts.join(", ")}`);
  }
  // A host-only declaration has no sandbox to report from.
  if (sandboxReportDir && reportEligibility === true) {
    details.push(`sandbox reports: ${sandboxReportDir}/<session id>`);
  } else if (sandboxReportDir && reportEligibility === undefined && !launch?.host_only) {
    details.push("sandbox report mount eligibility unavailable");
  }
  if (agent.provider_versions?.length) details.push(`provider versions: ${agent.provider_versions.join(", ")}`);
  if (agent.profile) details.push(...profileDetails(agent.profile));
  details.push(`native replies: ${agent.replies ? "yes" : "no"}`);
  if (agent.reply_fallback) {
    const label = (key: { kind: string; value: string }) =>
      key.kind === "named" ? key.value : JSON.stringify(key.value);
    const always = agent.reply_fallback.allow_always?.length
      ? `, allow always [${agent.reply_fallback.allow_always.map(label).join(", ")}]`
      : "";
    details.push(
      `reply fallback: allow [${agent.reply_fallback.allow.map(label).join(", ")}], deny [${agent.reply_fallback.deny
        .map(label)
        .join(", ")}]${always}`,
    );
  }
  for (const mount of agent.sandbox_mounts ?? []) {
    const lists: [string, string[] | undefined][] = [
      ["refreshed each launch", mount.copy_files?.filter((name) => !mount.preserve_files?.includes(name))],
      ["seeded when absent", mount.copy_dirs],
      ["kept once present", mount.preserve_files],
      ["imports followed in", mount.follow_imports_in],
      ["home files", mount.home_seed_files?.map((file) => file.name)],
    ];
    const parts = lists.flatMap(([label, names]) => (names?.length ? [`${label}: ${names.join(", ")}`] : []));
    details.push(
      `sandbox mount: copies ~/${mount.host_dir} into the sandbox at /root/${mount.container_dir}${
        parts.length ? ` (${parts.join("; ")})` : ""
      }; new stores are also seeded from the bundled ${displayAgentText(agent.tool)} defaults`,
    );
  }
  const acp = agent.acp;
  if (acp) {
    details.push(`Provides ACP agent ${acp.id} (${acp.display_name}) through proxy ${acp.proxy.command}`);
    if (acp.structured_fork !== undefined) {
      details.push(`ACP Structured view fork: ${acp.structured_fork ? "yes" : "no"}`);
    }
    if (acp.aliases?.length) details.push(`ACP aliases: ${acp.aliases.join(", ")}`);
    if (acp.adapter_args?.length) details.push(`ACP adapter arguments: ${acp.adapter_args.map(displayArg).join(" ")}`);
    if (acp.adapter) {
      details.push(`ACP adapter: ${acp.adapter.upstream_package}@${acp.adapter.upstream_pin}`);
      details.push(
        `ACP adapter directory: ${acp.adapter.package_dir}; its package.json and package-lock.json are part of this approval`,
      );
      const cli = acp.adapter.agent_cli;
      if (cli) {
        details.push(
          `ACP agent CLI: ${cli.binary} (${cli.display_name ?? acp.display_name}), passed to the adapter in ${cli.env}`,
        );
      }
      const binary = acp.adapter.binary;
      if (binary) {
        const assets = Object.entries(binary.assets).map(([target, asset]) => `${target} = ${asset}`);
        const digests = binary.digests === "sha256_asset" ? "sha256 asset" : "release API";
        details.push(`ACP adapter binaries: ${assets.join(", ")}; digests from ${digests}`);
      }
    }
    const hostOnly = acp.env?.host_only ?? [];
    if (acp.env?.allowlist?.length) {
      const keys = acp.env.allowlist.map((key) => (hostOnly.includes(key) ? `${key} (host only)` : key));
      details.push(`ACP env forwarded: ${keys.join(", ")}`);
    }
    const defaults = Object.entries(acp.env?.defaults ?? {});
    if (defaults.length > 0) {
      details.push(`ACP env defaults: ${defaults.map(([key, value]) => `${key}=${value}`).join(", ")}`);
    }
    if (acp.compat) {
      const parts: string[] = [];
      if (acp.compat.expected_agent_name) parts.push(`name ${acp.compat.expected_agent_name}`);
      if (acp.compat.min_version) parts.push(`min version ${acp.compat.min_version}`);
      for (const [name, min] of Object.entries(acp.compat.capability_min_versions ?? {})) {
        parts.push(`${name} from ${min}`);
      }
      details.push(`ACP compat: ${parts.join("; ")}`);
    }
    if (acp.profile?.modes?.length) {
      details.push(`ACP modes: ${acp.profile.modes.map((m) => `${m.id} (${m.approval_class})`).join(", ")}`);
    }
    if (acp.profile?.initial_mode) details.push(`ACP initial mode: ${acp.profile.initial_mode}`);
    if (acp.transcript_shared_with_cli !== undefined) {
      details.push(`ACP conversation resumable in the agent's CLI: ${acp.transcript_shared_with_cli ? "yes" : "no"}`);
    }
    details.push(
      `ACP failure policy: ${acp.failure_policy === "refuse" ? "refuse the session" : "start on the neutral boot"}`,
    );
  }
  return details.map(displayAgentText);
}
