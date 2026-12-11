// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen, within } from "@testing-library/react";

import type {
  Approval,
  ApprovalDecision,
  Elicitation,
  ElicitationQuestion,
  ElicitationResolution,
} from "../../lib/acpTypes";
import type { AcpContext } from "./AcpRuntime";
import { NeedsYouBar } from "./NeedsYouBar";

afterEach(cleanup);

const approval = (nonce: string, name: string, at: string, extra: Partial<Approval> = {}): Approval => ({
  nonce,
  tool_call: { id: `t-${nonce}`, name, kind: "execute", args_preview: "{}", started_at: at },
  destructive: false,
  requested_at: at,
  resolved: null,
  ...extra,
});
const branchQuestion: ElicitationQuestion = {
  field_key: "branch",
  title: "Branch",
  description: null,
  required: true,
  kind: "free_text",
  options: [],
};
const question = (nonce: string, at: string): Elicitation => ({
  mode: "form",
  nonce,
  message: "Which branch?",
  questions: [branchQuestion],
  requested_at: at,
  resolved: null,
});

function setup() {
  const resolveApproval = vi
    .fn<(nonce: string, decision: ApprovalDecision, optionId?: string) => Promise<void>>()
    .mockResolvedValue(undefined);
  const resolveElicitation = vi
    .fn<(nonce: string, resolution: ElicitationResolution) => Promise<void>>()
    .mockResolvedValue(undefined);
  const onKeepPlanning = vi.fn();
  const ctx = (approvals: Approval[], elicitations: Elicitation[] = []) =>
    ({
      state: { pendingApprovals: approvals, pendingElicitations: elicitations },
      snapshotSeen: true,
      resolveApproval,
      resolveElicitation,
    }) as unknown as AcpContext;
  const view = render(<NeedsYouBar ctx={ctx([])} onKeepPlanning={onKeepPlanning} />);
  const show = (approvals: Approval[], elicitations: Elicitation[] = []) =>
    view.rerender(<NeedsYouBar ctx={ctx(approvals, elicitations)} onKeepPlanning={onKeepPlanning} />);
  return { show, resolveApproval, resolveElicitation, onKeepPlanning };
}

const bar = () => screen.getByRole("region", { name: "Needs you" });
const answer = () => fireEvent.click(within(bar()).getByRole("button", { name: "Answer" }));
const sheet = () => screen.getByRole("dialog");

describe("NeedsYouBar", () => {
  it("shows nothing while nothing waits, and a new request lands folded in the bar", () => {
    const { show } = setup();
    expect(screen.queryByRole("region", { name: "Needs you" })).toBeNull();

    show([approval("a1", "Bash", "2026-12-11T10:00:00Z")]);
    expect(bar().textContent).toContain("Approval needed: Bash");
    expect(screen.queryByRole("dialog")).toBeNull();
  });

  it("opens on the oldest request, counts them all, and answers through the same buttons as the card", () => {
    const { show, resolveApproval } = setup();
    show([approval("a2", "Write", "2026-12-11T10:00:02Z"), approval("a1", "Bash", "2026-12-11T10:00:01Z")]);
    expect(within(bar()).getByRole("status").textContent).toBe("2 need you");

    answer();
    expect(sheet().getAttribute("aria-label")).toBe("Approval needed: Bash");
    expect(within(sheet()).getByText("1 of 2")).toBeTruthy();
    fireEvent.click(within(sheet()).getByRole("button", { name: "Allow" }));
    expect(resolveApproval).toHaveBeenCalledWith("a1", "Allow", undefined);
  });

  it("shows the next request at the same place after one is answered, and closes with the last", () => {
    const { show } = setup();
    const [a, b, c] = [
      approval("a", "Bash", "2026-12-11T10:00:01Z"),
      approval("b", "Write", "2026-12-11T10:00:02Z"),
      approval("c", "Read", "2026-12-11T10:00:03Z"),
    ];
    show([a, b, c]);
    answer();
    fireEvent.click(within(sheet()).getByRole("button", { name: "Next request" }));
    expect(sheet().getAttribute("aria-label")).toBe("Approval needed: Write");

    // The snapshot drops b, as it does after an answer here or on another device.
    show([a, c]);
    expect(sheet().getAttribute("aria-label")).toBe("Approval needed: Read");
    expect(within(sheet()).getByText("2 of 2")).toBeTruthy();

    show([]);
    expect(screen.queryByRole("dialog")).toBeNull();
    expect(screen.queryByRole("region", { name: "Needs you" })).toBeNull();

    show([approval("d", "Grep", "2026-12-11T10:00:04Z")]);
    expect(bar().textContent).toContain("Grep");
    expect(screen.queryByRole("dialog")).toBeNull();
  });

  it("keeps a typed answer when the sheet folds to the chat and opens again", () => {
    const { show, resolveElicitation } = setup();
    show([], [question("q1", "2026-12-11T10:00:00Z")]);
    answer();
    fireEvent.change(within(sheet()).getByPlaceholderText("Type your answer"), { target: { value: "main" } });

    fireEvent.click(within(sheet()).getByRole("button", { name: "Show in chat" }));
    expect(screen.queryByRole("dialog")).toBeNull();
    expect(document.activeElement).toBe(within(bar()).getByRole("button", { name: "Answer" }));

    answer();
    fireEvent.click(within(sheet()).getByRole("button", { name: "Submit" }));
    expect(resolveElicitation).toHaveBeenCalledWith("q1", { action: "accept", answers: { branch: "main" } });
  });

  it("stays open on a request whose answer is refused", async () => {
    const { show, resolveElicitation } = setup();
    resolveElicitation.mockRejectedValueOnce(new Error("422"));
    show([], [question("q1", "2026-12-11T10:00:00Z")]);
    answer();
    fireEvent.change(within(sheet()).getByPlaceholderText("Type your answer"), { target: { value: "main" } });
    fireEvent.click(within(sheet()).getByRole("button", { name: "Submit" }));
    expect(await within(sheet()).findByText("Could not reach the server. Try again.")).toBeTruthy();
    expect(sheet().getAttribute("aria-label")).toBe("Question: Which branch?");
  });

  it("folds on Escape and hands focus back to Answer", () => {
    const { show } = setup();
    show([approval("a1", "Bash", "2026-12-11T10:00:00Z")]);
    answer();
    fireEvent.keyDown(sheet(), { key: "Escape" });
    expect(screen.queryByRole("dialog")).toBeNull();
    expect(document.activeElement).toBe(within(bar()).getByRole("button", { name: "Answer" }));
  });

  it("declines a plan with Keep planning and hands over to the composer, sending nothing else", async () => {
    const { show, resolveApproval, resolveElicitation, onKeepPlanning } = setup();
    show([approval("p1", "ExitPlanMode", "2026-12-11T10:00:00Z", { plan: "# Plan\n\n1. Do it" })]);
    expect(bar().textContent).toContain("Plan ready");
    answer();
    fireEvent.click(within(sheet()).getByRole("button", { name: "Keep planning" }));
    await vi.waitFor(() => expect(onKeepPlanning).toHaveBeenCalledOnce());
    expect(resolveApproval.mock.calls).toEqual([["p1", "Deny"]]);
    expect(resolveElicitation).not.toHaveBeenCalled();
    expect(screen.queryByRole("dialog")).toBeNull();
  });
});
