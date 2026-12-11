import { describe, expect, it } from "vitest";
import type { Approval, Elicitation } from "../../lib/acpTypes";
import { needsYouItems } from "./needsYou";

const approval = (nonce: string, at: string, extra: Partial<Approval> = {}): Approval => ({
  nonce,
  tool_call: { id: `t-${nonce}`, name: "Bash", kind: "execute", args_preview: "{}", started_at: at },
  destructive: false,
  requested_at: at,
  resolved: null,
  ...extra,
});
const question = (nonce: string, at: string, title: string | null = null): Elicitation => ({
  mode: "form",
  nonce,
  message: "Which branch?",
  title,
  questions: [],
  requested_at: at,
  resolved: null,
});
const link = (nonce: string, at: string): Elicitation => ({
  mode: "url",
  nonce,
  message: "Sign in to GitHub",
  url: "https://example.com",
  elicitation_id: "e1",
  requested_at: at,
  resolved: null,
});

describe("needsYouItems", () => {
  it("orders every kind by when it was asked, oldest first", () => {
    const items = needsYouItems(
      [approval("a2", "2026-12-11T10:00:03Z"), approval("a1", "2026-12-11T10:00:01Z")],
      [question("q1", "2026-12-11T10:00:02Z"), link("l1", "2026-12-11T10:00:00Z")],
    );
    expect(items.map((i) => i.nonce)).toEqual(["l1", "a1", "q1", "a2"]);
  });

  it("keeps approvals before questions, each in arrival order, when the times tie", () => {
    const at = "2026-12-11T10:00:00Z";
    const items = needsYouItems([approval("a1", at), approval("a2", at)], [question("q1", at)]);
    expect(items.map((i) => i.nonce)).toEqual(["a1", "a2", "q1"]);
  });

  it.each<[string, Approval | Elicitation, string, string, string]>([
    ["a tool approval", approval("a", "2026-12-11T10:00:00Z"), "approval", "Approval needed", "Bash"],
    [
      "a destructive approval",
      approval("a", "2026-12-11T10:00:00Z", { destructive: true }),
      "approval",
      "Destructive action",
      "Bash",
    ],
    [
      "an answer list",
      approval("a", "2026-12-11T10:00:00Z", {
        choice: true,
        options: [{ option_id: "o", name: "Yes", kind: "allow_once" }],
      }),
      "approval",
      "Question",
      "Bash",
    ],
    ["a plan", approval("a", "2026-12-11T10:00:00Z", { plan: "# Plan" }), "plan", "Plan ready", "Bash"],
    ["a question", question("q", "2026-12-11T10:00:00Z"), "question", "Question", "Which branch?"],
    ["a titled question", question("q", "2026-12-11T10:00:00Z", "Branch"), "question", "Question", "Branch"],
    ["a link", link("l", "2026-12-11T10:00:00Z"), "link", "Link requested", "Sign in to GitHub"],
  ])("names %s", (_, request, kind, label, title) => {
    const items = "tool_call" in request ? needsYouItems([request], []) : needsYouItems([], [request]);
    expect(items).toEqual([expect.objectContaining({ kind, label, title })]);
  });

  it("is empty with nothing pending", () => {
    expect(needsYouItems([], [])).toEqual([]);
  });
});
