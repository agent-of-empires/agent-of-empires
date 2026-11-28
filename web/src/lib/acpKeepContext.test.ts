import { describe, expect, it } from "vitest";
import { switchViewCopy, terminalSwitchPlan } from "./acpKeepContext";
import type { TerminalCheck, TerminalSwitchReason } from "./api";

const check = (context: TerminalCheck["context"], reason: TerminalSwitchReason | null = null): TerminalCheck => ({
  context,
  reason,
  agent: "codex",
  container: null,
});

describe("switchViewCopy", () => {
  it("non-resumable agents restart with a fresh conversation", () => {
    expect(switchViewCopy(false).body).toContain("fresh conversation");
    expect(switchViewCopy(true).body).toContain("continues in structured view");
  });

  it("never names tmux or the daemon", () => {
    expect(switchViewCopy(true).body + switchViewCopy(false).body).not.toMatch(/tmux|daemon/);
  });
});

describe("terminalSwitchPlan", () => {
  it.each([
    ["continues", null, "continue", /continues in the terminal/],
    ["continues", "earlier_conversation", "continue", /earlier conversation/],
    ["starts_fresh", "agent_not_resumable", "fresh", /new conversation starts/],
    ["command_decides", "command_selects_conversation", undefined, /command picks which conversation/],
  ] as const)("%s (%s) is confirmable and sends %s", (context, reason, conversation, body) => {
    const plan = terminalSwitchPlan(check(context, reason));
    expect(plan.confirmDisabled).toBe(false);
    expect(plan.conversation).toBe(conversation);
    expect(plan.body).toMatch(body);
    expect(plan.body).not.toMatch(/tmux|daemon|--resume/);
  });

  it.each([
    ["conversation_not_bound", /set-session-id/],
    ["sandboxed", /sandbox/],
    ["handoff_pending", /still finishing/],
    ["no_terminal_tool", /codex has no terminal tool/],
    ["context_unconfirmed", /still being saved/],
    ["command_selector_conflict", /remove the session flag/i],
    ["session_changed", /try again/],
    ["not_structured", /isn't in structured view/],
  ] as const)("blocked (%s) disables confirm and says why", (reason, body) => {
    const plan = terminalSwitchPlan(check("blocked", reason));
    expect(plan.confirmDisabled).toBe(true);
    expect(plan.conversation).toBeUndefined();
    expect(plan.body).toMatch(body);
  });

  it("names a stopped sandbox", () => {
    const plan = terminalSwitchPlan({ ...check("blocked", "sandboxed"), container: "stopped" });
    expect(plan.body).toMatch(/is stopped/);
  });

  it("resumable agents qualify the continuity promise in both directions", () => {
    expect(switchViewCopy(true, true).body).toContain("when it has a saved transcript, otherwise it starts fresh");
    expect(switchViewCopy(false, true).body).toContain(
      "when it can be resumed with `--resume`, otherwise the agent starts fresh",
    );
  });
});
