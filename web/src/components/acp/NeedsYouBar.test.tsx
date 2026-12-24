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
import { UrlElicitationCard } from "./UrlElicitationCard";

const connection = vi.hoisted(() => ({ down: false }));
vi.mock("../../lib/connectionState", () => ({
  useServerDown: () => connection.down,
  OFFLINE_TITLE: "Disconnected",
}));

afterEach(() => {
  cleanup();
  connection.down = false;
});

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

function setup(canDecide = (_nonce: string) => true) {
  const resolveApproval = vi
    .fn<(nonce: string, decision: ApprovalDecision, optionId?: string) => Promise<void>>()
    .mockResolvedValue(undefined);
  const resolveElicitation = vi
    .fn<(nonce: string, resolution: ElicitationResolution) => Promise<void>>()
    .mockResolvedValue(undefined);
  const onKeepPlanning = vi.fn();
  const onEmptied = vi.fn();
  const ctx = (approvals: Approval[], elicitations: Elicitation[] = []) =>
    ({
      state: { pendingApprovals: approvals, pendingElicitations: elicitations },
      snapshotSeen: true,
      resolveApproval,
      resolveElicitation,
    }) as unknown as AcpContext;
  const bar = (approvals: Approval[], elicitations: Elicitation[] = []) => (
    <NeedsYouBar
      ctx={ctx(approvals, elicitations)}
      canDecide={canDecide}
      onKeepPlanning={onKeepPlanning}
      onEmptied={onEmptied}
    />
  );
  const view = render(bar([]));
  const show = (approvals: Approval[], elicitations: Elicitation[] = []) => view.rerender(bar(approvals, elicitations));
  return { show, resolveApproval, resolveElicitation, onKeepPlanning, onEmptied };
}

const plan = (nonce: string, at: string) => approval(nonce, "ExitPlanMode", at, { plan: "# Plan\n\n1. Do it" });
const link = (nonce: string, at: string): Elicitation => ({
  mode: "url",
  nonce,
  message: "Sign in to continue",
  url: "https://example.com/sign-in",
  elicitation_id: `e-${nonce}`,
  requested_at: at,
  resolved: null,
});
const never = () => new Promise<void>(() => {});
const bar = () => screen.getByRole("region", { name: "Needs you" });
const answer = () => fireEvent.click(within(bar()).getByRole("button", { name: "Answer" }));
const sheet = () => screen.getByRole("dialog");
const label = () => sheet().getAttribute("aria-label");
const allowIn = (el: HTMLElement) =>
  within(el)
    .getAllByRole("button")
    .find((b) => /^\W*Allow/.test(b.textContent ?? ""))!;

describe("NeedsYouBar", () => {
  it("limits a handshake decision to its own request when stepping through the sheet", () => {
    const { show, resolveApproval } = setup((nonce) => nonce === "original");
    show([approval("original", "Bash", "2026-12-11T10:00:01Z"), plan("other", "2026-12-11T10:00:02Z")]);
    answer();
    expect(allowIn(sheet()).hasAttribute("disabled")).toBe(false);
    fireEvent.click(within(sheet()).getByRole("button", { name: "Next request" }));
    expect(allowIn(sheet()).hasAttribute("disabled")).toBe(true);
    fireEvent.click(within(sheet()).getByRole("button", { name: "Keep planning" }));
    expect(resolveApproval).not.toHaveBeenCalled();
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
    expect(await within(sheet()).findByText("Could not submit response. Try again.")).toBeTruthy();
    expect(sheet().getAttribute("aria-label")).toBe("Question: Which branch?");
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

  it.each([
    ["only allows", [{ option_id: "ok", name: "Yes", kind: "allow_once" as const }], undefined],
    [
      "is an answer list",
      [
        { option_id: "ok", name: "Yes", kind: "allow_once" as const },
        { option_id: "no", name: "No", kind: "reject_once" as const },
      ],
      true,
    ],
  ])("offers no Keep planning on a plan whose request %s", (_, options, choice) => {
    const { show } = setup();
    show([approval("p1", "ExitPlanMode", "2026-12-11T10:00:00Z", { plan: "# Plan", options, choice })]);
    answer();
    expect(sheet().getAttribute("aria-label")).toMatch(/^(Approval needed|Question):/);
    expect(within(sheet()).queryByRole("button", { name: "Keep planning" })).toBeNull();
  });

  it("offers Keep planning when the plan's options include a reject", () => {
    const { show } = setup();
    const options = [
      { option_id: "ok", name: "Yes", kind: "allow_once" as const },
      { option_id: "no", name: "No", kind: "reject_once" as const },
    ];
    show([approval("p1", "ExitPlanMode", "2026-12-11T10:00:00Z", { plan: "# Plan", options })]);
    answer();
    expect(within(sheet()).getByRole("button", { name: "Keep planning" })).toBeTruthy();
  });

  it("sends one decision on a plan at a time, across Allow and Keep planning", async () => {
    const { show, resolveApproval, onKeepPlanning } = setup();
    resolveApproval.mockImplementation(never);
    show([plan("p1", "2026-12-11T10:00:00Z"), plan("p2", "2026-12-11T10:00:01Z")]);
    answer();
    const keep = () => within(sheet()).getByRole("button", { name: "Keep planning" });
    fireEvent.click(keep());
    fireEvent.click(keep());
    fireEvent.click(allowIn(sheet()));
    fireEvent.click(within(sheet()).getByRole("button", { name: "Next request" }));
    fireEvent.click(allowIn(sheet()));
    fireEvent.click(keep());
    expect(resolveApproval.mock.calls.map(([nonce, decision]) => `${nonce} ${decision}`)).toEqual([
      "p1 Deny",
      "p2 Allow",
    ]);
    expect(onKeepPlanning).not.toHaveBeenCalled();
  });

  it("opens a requested link once, whichever card opens it again after a refused answer", async () => {
    const { show, resolveElicitation } = setup();
    const opened = vi.spyOn(window, "open").mockImplementation(() => ({ opener: null }) as Window);
    resolveElicitation.mockRejectedValueOnce(new Error("503"));
    const l = link("u1", "2026-12-11T10:00:00Z");
    render(
      <div data-testid="transcript">
        <UrlElicitationCard elicitation={l} stale={false} onResolve={(r) => resolveElicitation("u1", r)} />
      </div>,
    );
    show([], [l]);
    answer();
    fireEvent.click(within(sheet()).getByRole("button", { name: "Open link" }));
    expect(
      await within(screen.getByTestId("transcript")).findByText("Could not reach the server. Try again."),
    ).toBeTruthy();
    fireEvent.click(within(screen.getByTestId("transcript")).getByRole("button", { name: "Open link" }));
    expect([opened.mock.calls.length, resolveElicitation.mock.calls.length]).toEqual([1, 2]);
  });

  it("keeps showing the request on screen as others come and go, and falls back to its place once it goes", () => {
    const { show } = setup();
    const [a, b, c, d] = [
      approval("a", "Bash", "2026-12-11T10:00:00Z"),
      approval("b", "Read", "2026-12-11T10:00:01Z"),
      approval("c", "Write", "2026-12-11T10:00:02Z"),
      approval("d", "Edit", "2026-12-11T10:00:03Z"),
    ];
    show([a, b, c]);
    answer();
    fireEvent.click(within(sheet()).getByRole("button", { name: "Next request" }));
    show([b, c]);
    expect(label(), "an older one goes").toBe("Approval needed: Read");
    fireEvent.click(within(sheet()).getByRole("button", { name: "Next request" }));
    show([b]);
    expect(label(), "the shown one goes").toBe("Approval needed: Read");
    show([b, d]);
    expect(label(), "a newer one comes").toBe("Approval needed: Read");
  });
});
