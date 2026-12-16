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
});
