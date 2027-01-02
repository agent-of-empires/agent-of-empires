// @vitest-environment jsdom
import { render } from "@testing-library/react";
import { describe, expect, it } from "vitest";
import type { PluginAgentIntegration, PluginInstallConsent, PluginUpdateConsent } from "../../../lib/api";
import { PluginInstallConsentModal } from "../PluginInstallConsentModal";
import { PluginUpdateConsentModal } from "../PluginUpdateConsentModal";

const integration: PluginAgentIntegration = {
  tool: "acme\u202ehelper",
  command: "agent --run",
  provider_versions: ["^1"],
  replies: false,
  launch: { container_env: { ACME_HOME: "/state\u001b[2J" }, oneshot_flag: "-p" },
  detection: { mode: "native_only" },
  profile: { todos: true, mcp_prefixes: ["mcp__acme__"], memory_path_regex: "memory/\u202e[a-z]+\\.md$" },
  reply_fallback: { allow: [{ kind: "literal", value: "y" }], deny: [{ kind: "literal", value: "n" }] },
};
const install: PluginInstallConsent = {
  id: "acme.plugin",
  version: "1.0.0",
  source: "gh:acme/plugin",
  notice: "notice",
  unverified: false,
  validation: "community",
  capabilities: [],
  ui: [{ slot: "page", id: "board", terminal: "bin/board --all" }],
  agent_integrations: [integration],
  build_steps: [],
  sandbox_report_dir: "/tmp/aoe-hooks",
  fingerprint: "abc",
};
const update: PluginUpdateConsent = {
  id: "acme.plugin",
  from_version: "0.9.0",
  to_version: "1.0.0",
  notice_version: "1.0.0",
  notice_source: "gh:example/plugin",
  prior_capabilities: [],
  new_capabilities: [],
  added_capabilities: [],
  removed_capabilities: [],
  ui: [{ slot: "page", id: "board", terminal: "bin/board --all" }],
  agent_integrations: [integration],
  build_steps: [],
  sandbox_report_dir: "/tmp/aoe-hooks",
  runtime_change: null,
  trust_downgrade: false,
  replaced_files: [],
  fingerprint: "abc",
  stays_active_if_declined: true,
  changelog: { entries: [], truncated: false, unavailable_reason: null, more_url: null },
};
const noop = () => {};

describe("plugin agent consent", () => {
  it.each(["install", "update"] as const)("discloses only the actual sandbox report tools in %s", (mode) => {
    const agents: PluginAgentIntegration[] = [
      { tool: "host-capture", command: "host-capture" },
      { tool: "sandbox-capture", command: "sandbox-capture" },
    ];
    const eligibility = { agent_integrations: agents, sandbox_report_tools: ["sandbox-capture"] };
    const view =
      mode === "install"
        ? render(
            <PluginInstallConsentModal
              consent={{ ...install, ...eligibility }}
              busy={false}
              error={null}
              onApprove={noop}
              onClose={noop}
            />,
          )
        : render(
            <PluginUpdateConsentModal
              consent={{ ...update, ...eligibility }}
              name="Acme"
              fromVersion="0.9.0"
              toVersion="1.0.0"
              changelog={update.changelog}
              busy={false}
              error={null}
              onApprove={noop}
              onClose={noop}
            />,
          );
    const rows = view.getByTestId(`plugin-${mode}-agent-integrations`).querySelectorAll("li");
    expect(rows).toHaveLength(2);
    expect(rows[0].textContent).not.toContain("sandbox reports:");
    expect(rows[0].textContent).not.toContain("sandbox report mount eligibility unavailable");
    expect(rows[1].textContent).toContain("sandbox reports: /tmp/aoe-hooks/<session id>");
  });

  it.each(["install", "update"] as const)("renders safe declaration details for %s", (mode) => {
    const view =
      mode === "install"
        ? render(
            <PluginInstallConsentModal consent={install} busy={false} error={null} onApprove={noop} onClose={noop} />,
          )
        : render(
            <PluginUpdateConsentModal
              consent={update}
              name="Acme"
              fromVersion="0.9.0"
              toVersion="1.0.0"
              changelog={update.changelog}
              busy={false}
              error={null}
              onApprove={noop}
              onClose={noop}
            />,
          );
    const text = view.getByTestId(`plugin-${mode}-agent-integrations`).textContent ?? "";
    expect(text).toContain("acme\\u{202e}helper: agent --run");
    expect(text).toContain("sandbox environment: ACME_HOME=/state\\u{1b}[2J");
    expect(text).toContain("detection: native_only");
    expect(text).toContain("sandbox report mount eligibility unavailable");
    expect(text).not.toContain("sandbox reports:");
    expect(text).toContain("profile: todos");
    expect(text).toContain("profile mcp prefixes: mcp__acme__");
    expect(text).toContain("profile memory path regex (runs in the browser): memory/\\u{202e}[a-z]+\\.md$");
    expect(text).toContain('reply fallback: allow ["y"], deny ["n"]');
    expect(text).not.toContain("\u202e");
    expect(view.getByTestId("plugin-terminal-views").textContent).toContain("$ bin/board --all");
    expect(text).not.toContain("\u001b");
  });
});
