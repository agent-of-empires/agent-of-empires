// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, render, screen, within } from "@testing-library/react";

import type {
  Approval,
  ApprovalDecision,
  Elicitation,
  ElicitationQuestion,
  ElicitationResolution,
} from "../../lib/acpTypes";
import type { AcpContext } from "./AcpRuntime";
import { AskUserQuestionCard } from "./AskUserQuestionCard";
import { NeedsYouBar } from "./NeedsYouBar";
import { needsYouItems } from "./needsYou";
import { NeedsYouSheet } from "./NeedsYouSheet";
import { SessionMcpAccessModal } from "../SessionMcpAccessModal";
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

function setup() {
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
    <NeedsYouBar ctx={ctx(approvals, elicitations)} onKeepPlanning={onKeepPlanning} onEmptied={onEmptied} />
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
// A sheet on one plan; `open` false is the folded sheet a phone keeps mounted under the composer.
const planSheet = (open: boolean, onFold = () => {}) => (
  <NeedsYouSheet
    items={needsYouItems([plan("p1", "2026-12-11T10:00:00Z")], [])}
    index={0}
    open={open}
    moves={() => 0}
    snapshotSeen
    onIndex={() => {}}
    onFold={onFold}
    onShowInChat={() => {}}
    onKeepPlanning={() => {}}
    onGone={() => {}}
    resolveApproval={never}
    resolveElicitation={never}
  />
);
// A dialog from elsewhere in the app, then a sheet folded with its plan viewer left open, both modal in the DOM.
function dialogOverFoldedSheet() {
  const onClose = vi.fn();
  const dialog = (sheetOpen: boolean) => (
    <>
      <SessionMcpAccessModal sessionTitle="alpha" current="inherit" onSave={never as never} onClose={onClose} />
      {planSheet(sheetOpen)}
    </>
  );
  const view = render(dialog(true));
  fireEvent.click(
    within(screen.getByRole("dialog", { name: /^Plan ready/ })).getByRole("button", { name: "View plan" }),
  );
  view.rerender(dialog(false));
  return { onClose, dialog: screen.getByRole("dialog", { name: "Edit aoe tools reach" }) };
}
// A browser drops focus to the body when the element holding it is hidden, as a folding sheet's is.
function looseFocus() {
  const holder = document.body.appendChild(document.createElement("button"));
  holder.focus();
  holder.remove();
}
const allowIn = (el: HTMLElement) =>
  within(el)
    .getAllByRole("button")
    .find((b) => /^\W*Allow/.test(b.textContent ?? ""))!;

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

  it("shows one draft of a question in the transcript's card and the sheet, typed in either", () => {
    const { show } = setup();
    const q = question("q1", "2026-12-11T10:00:00Z");
    render(
      <div data-testid="transcript">
        <AskUserQuestionCard elicitation={q} onResolve={never} />
      </div>,
    );
    const field = (el: HTMLElement) => within(el).getByPlaceholderText<HTMLInputElement>("Type your answer");
    show([], [q]);
    fireEvent.change(field(screen.getByTestId("transcript")), { target: { value: "feat" } });
    answer();
    expect(field(sheet()).value, "typed in the transcript").toBe("feat");
    fireEvent.change(field(sheet()), { target: { value: "main" } });
    expect(field(screen.getByTestId("transcript")).value, "typed in the sheet").toBe("main");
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

  it("closes a plan viewer opened in the sheet when the sheet steps to another request", () => {
    const { show } = setup();
    show([plan("p1", "2026-12-11T10:00:00Z"), approval("a", "Bash", "2026-12-11T10:00:01Z")]);
    answer();
    fireEvent.click(within(sheet()).getByRole("button", { name: "View plan" }));
    expect(screen.queryByRole("dialog", { name: "Plan" }), "viewer open").not.toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "Next request" }));
    expect(screen.queryByRole("dialog", { name: "Plan", hidden: true }), "not even under a hidden card").toBeNull();
  });

  it("hands a late Keep planning to the composer however the queue moves, unless the user moved the sheet", async () => {
    // `move` gets the plan's removal, to run where the case needs it.
    const cases: [string, number, (planGoes: () => void) => void, number][] = [
      ["the plan goes first, nothing left", 1, (planGoes) => planGoes(), 1],
      ["the plan goes first, another left", 2, (planGoes) => planGoes(), 1],
      ["the user steps", 2, () => fireEvent.click(screen.getByRole("button", { name: "Next request" })), 0],
      ["the user folds", 2, () => fireEvent.keyDown(sheet(), { key: "Escape" }), 0],
      [
        "the user folds and opens again",
        2,
        () => {
          fireEvent.keyDown(sheet(), { key: "Escape" });
          answer();
        },
        0,
      ],
      [
        "the plan goes first, then the user opens the next plan's viewer",
        2,
        (planGoes) => {
          planGoes();
          fireEvent.click(within(sheet()).getByRole("button", { name: "View plan" }));
        },
        0,
      ],
      [
        "the plan goes first, then the user holds a button in the next request",
        2,
        (planGoes) => {
          planGoes();
          fireEvent.pointerDown(within(sheet()).getByRole("button", { name: "Keep planning" }));
        },
        0,
      ],
      [
        "the plan goes first, then the user types in the sheet",
        2,
        (planGoes) => {
          planGoes();
          fireEvent.keyDown(sheet(), { key: "a" });
        },
        0,
      ],
      [
        "the plan goes first, then the user Shift+Tabs round the sheet",
        2,
        (planGoes) => {
          planGoes();
          sheet().focus();
          // The sheet's focus trap wraps this Tab and stops it at the document.
          fireEvent.keyDown(sheet(), { key: "Tab", shiftKey: true });
        },
        0,
      ],
    ];
    const seen: [string, number, number][] = [];
    for (const [name, plans, move] of cases) {
      // Fresh nonces: a request's shared state outlives the previous case's unmount by a microtask.
      const queue = [plan(`${name} 1`, "2026-12-11T10:00:00Z"), plan(`${name} 2`, "2026-12-11T10:00:01Z")].slice(
        0,
        plans,
      );
      const { show, resolveApproval, onKeepPlanning } = setup();
      let finish!: () => void;
      const declined = new Promise<void>((r) => (finish = r));
      resolveApproval.mockReturnValue(declined);
      show(queue);
      answer();
      fireEvent.click(within(sheet()).getByRole("button", { name: "Keep planning" }));
      move(() => show(queue.slice(1)));
      // The sheet's continuation was chained on `declined` first, so it has run once this await resumes.
      await act(async () => {
        finish();
        await declined;
      });
      seen.push([name, resolveApproval.mock.calls.length, onKeepPlanning.mock.calls.length]);
      cleanup();
    }
    expect(seen).toEqual(cases.map(([name, , , calls]) => [name, 1, calls]));
  });

  it("lets a folded sheet's plan viewer hold neither Tab nor Escape", () => {
    const onClose = vi.fn();
    const view = render(planSheet(true, onClose));
    fireEvent.click(within(sheet()).getByRole("button", { name: "View plan" }));
    view.rerender(planSheet(false, onClose));
    expect(fireEvent.keyDown(document.body, { key: "Tab" }), "Tab not swallowed").toBe(true);
    expect(fireEvent.keyDown(document.body, { key: "Escape" }), "Escape not taken").toBe(true);
    // The folded sheet stops being modal, but the plan viewer inside it still says it is.
    expect(document.querySelector("[hidden] > [role=dialog]")!.getAttribute("aria-modal")).toBe("false");
    expect(document.querySelectorAll('[hidden] [aria-modal="true"]')).toHaveLength(1);
  });

  it("leaves Escape with loose focus to a dialog shown over a folded sheet", () => {
    const { onClose } = dialogOverFoldedSheet();
    looseFocus();
    expect(document.activeElement).toBe(document.body);
    fireEvent.keyDown(document, { key: "Escape" });
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it("brings Tab from loose focus into a dialog shown over a folded sheet", () => {
    const { dialog } = dialogOverFoldedSheet();
    looseFocus();
    fireEvent.keyDown(document.body, { key: "Tab" });
    expect(dialog.contains(document.activeElement)).toBe(true);
  });

  it("disables Keep planning while the Daemon is disconnected, as the card's own buttons are", () => {
    const { show, resolveApproval } = setup();
    connection.down = true;
    show([plan("p1", "2026-12-11T10:00:00Z")]);
    answer();
    const keep = within(sheet()).getByRole<HTMLButtonElement>("button", { name: "Keep planning" });
    fireEvent.click(keep);
    expect([keep.disabled, resolveApproval.mock.calls.length]).toEqual([true, 0]);
  });

  it("hands focus on when the last request goes while the sheet holds it, and leaves it alone otherwise", () => {
    const { show, onEmptied } = setup();
    show([approval("a", "Bash", "2026-12-11T10:00:00Z")]);
    answer();
    expect(sheet().contains(document.activeElement)).toBe(true);
    show([]);
    expect(onEmptied, "from the sheet").toHaveBeenCalledOnce();

    show([approval("b", "Bash", "2026-12-11T10:00:01Z")]);
    answer();
    fireEvent.keyDown(sheet(), { key: "Escape" });
    show([]);
    expect(onEmptied, "from Answer").toHaveBeenCalledOnce();

    // A browser drops focus to the body when the focused answer button is disabled while it sends.
    show([approval("c", "Bash", "2026-12-11T10:00:02Z")]);
    answer();
    (document.activeElement as HTMLElement).blur();
    show([]);
    expect(onEmptied, "from an open sheet whose button lost focus").toHaveBeenCalledTimes(2);
  });

  it("keeps focus on an arrow that steps the sheet", () => {
    const { show } = setup();
    show([
      approval("a", "Bash", "2026-12-11T10:00:00Z"),
      approval("b", "Read", "2026-12-11T10:00:01Z"),
      approval("c", "Write", "2026-12-11T10:00:02Z"),
    ]);
    answer();
    const next = within(sheet()).getByRole("button", { name: "Next request" });
    next.focus();
    fireEvent.click(next);
    expect([label(), document.activeElement]).toEqual(["Approval needed: Read", next]);
  });
});
