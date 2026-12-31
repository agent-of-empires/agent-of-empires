// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen, within } from "@testing-library/react";

import type { FormElicitation, ElicitationQuestion, ElicitationResolution } from "../../lib/acpTypes";
import { setServerDown } from "../../lib/connectionState";
import { AskUserQuestionCard } from "./AskUserQuestionCard";

afterEach(() => {
  setServerDown(false);
  cleanup();
});

function q(overrides: Partial<ElicitationQuestion> & { field_key: string }): ElicitationQuestion {
  return { title: null, description: null, required: false, kind: "free_text", options: [], ...overrides };
}

function renderCard(questions: ElicitationQuestion[], overrides: Partial<FormElicitation> = {}) {
  const onResolve = vi.fn<(r: ElicitationResolution) => Promise<void>>().mockResolvedValue(undefined);
  const elicitation: FormElicitation = {
    mode: "form",
    nonce: "nonce-1",
    message: "Please answer the question",
    tool_call_id: null,
    questions,
    requested_at: "2026-01-01T00:00:00Z",
    resolved: null,
    ...overrides,
  };
  render(<AskUserQuestionCard elicitation={elicitation} canDecide onResolve={onResolve} />);
  return onResolve;
}

const submit = () => fireEvent.click(screen.getByRole("button", { name: "Submit" }));
const type = (value: string, placeholder = "Type your answer") =>
  fireEvent.change(screen.getByPlaceholderText(placeholder), { target: { value } });
const typeNumber = (value: string) => type(value, "Enter a number");
const check = (name: string) => fireEvent.click(screen.getByRole("checkbox", { name }));
const radio = (name: RegExp) => fireEvent.click(screen.getByRole("radio", { name }));
const clearAnswer = () => fireEvent.click(screen.getByRole("button", { name: "Clear answer" }));

const COLORS = [
  { value: "red", label: "red" },
  { value: "green", label: "green" },
];
const TAGS = ["a", "b", "c"].map((v) => ({ value: v, label: v }));

/** Each step runs, then Submit; the last step's expectation is an accepted payload or an error. */
type Step = [() => void, Record<string, unknown> | string];

it("revokes an edited form before submit and keeps the answer for a later valid capability", () => {
  const elicitation: FormElicitation = {
    mode: "form",
    nonce: "original",
    message: "Question",
    tool_call_id: null,
    questions: [q({ field_key: "answer" })],
    requested_at: "2026-01-01T00:00:00Z",
    resolved: null,
  };
  const onResolve = vi.fn().mockResolvedValue(undefined);
  const { rerender } = render(<AskUserQuestionCard elicitation={elicitation} canDecide onResolve={onResolve} />);
  type("retained answer");
  rerender(<AskUserQuestionCard elicitation={elicitation} canDecide={false} onResolve={onResolve} />);
  fireEvent.submit(screen.getByRole("alertdialog"));
  expect(onResolve).not.toHaveBeenCalled();
  rerender(<AskUserQuestionCard elicitation={elicitation} canDecide onResolve={onResolve} />);
  submit();
  expect(onResolve).toHaveBeenCalledWith({ action: "accept", answers: { answer: "retained answer" } });
});
describe("AskUserQuestionCard submission", () => {
  it("drops the error in every card for the request when an answer changes, and still validates the next submit", () => {
    const questions = [
      q({ field_key: "name", title: "Name", required: true }),
      q({ field_key: "tags", title: "Tags", required: true, kind: "multi_select", options: TAGS }),
    ];
    const onResolve = renderCard(questions);
    renderCard(questions);
    const [transcript, sheet] = screen.getAllByRole("alertdialog").map((card) => within(card));
    const submitTranscript = () => fireEvent.click(transcript!.getByRole("button", { name: "Submit" }));

    submitTranscript();
    expect(transcript!.getByText("Please answer: Name")).toBeTruthy();
    fireEvent.change(sheet!.getByPlaceholderText("Type your answer"), { target: { value: "Ada" } });
    expect(screen.queryByText(/^Please answer:/)).toBeNull();

    submitTranscript();
    expect(transcript!.getByText("Please answer: Tags")).toBeTruthy();
    expect(onResolve).not.toHaveBeenCalled();
    fireEvent.click(sheet!.getByRole("checkbox", { name: "a" }));
    expect(screen.queryByText(/^Please answer:/)).toBeNull();
  });

  it.each<[string, ElicitationQuestion[], Step[]]>([
    ["free text", [q({ field_key: "name" })], [[() => type("Ada"), { name: "Ada" }]]],
    [
      "required free text",
      [q({ field_key: "req", title: "Required", required: true })],
      [[() => {}, "Please answer: Required"]],
    ],
    [
      "email format",
      [q({ field_key: "mail", title: "Email", format: "email" })],
      [
        [() => type("not-an-email"), "Email is not a valid email"],
        [() => type("a@b.co"), { mail: "a@b.co" }],
      ],
    ],
    [
      "length and pattern",
      [q({ field_key: "code", title: "Code", min_length: 3, max_length: 10, pattern: "^[a-z]+$" })],
      [
        [() => type("ab"), "Code must be at least 3 characters"],
        [() => type("AB12"), "Code does not match the required format"],
        [() => type("abc"), { code: "abc" }],
      ],
    ],
    [
      "max length",
      [q({ field_key: "code", title: "Code", max_length: 3 })],
      [[() => type("toolong"), "Code must be at most 3 characters"]],
    ],
    // The server skips invalid regexes too.
    ["unparseable pattern", [q({ field_key: "any", pattern: "([" })], [[() => type("whatever"), { any: "whatever" }]]],
    [
      "single select",
      [q({ field_key: "color", title: "Pick a color", kind: "single_select", options: COLORS })],
      [[() => radio(/green/), { color: "green" }]],
    ],
    [
      "multi select toggles",
      [q({ field_key: "tags", kind: "multi_select", options: TAGS })],
      [
        [
          () => {
            check("a");
            check("b");
            check("a");
          },
          { tags: ["b"] },
        ],
      ],
    ],
    ["empty optional multi select", [q({ field_key: "tags", kind: "multi_select", options: TAGS })], [[() => {}, {}]]],
    [
      "multi select bounds",
      [
        q({
          field_key: "tags",
          title: "Tags",
          kind: "multi_select",
          required: true,
          min_items: 2,
          max_items: 2,
          options: TAGS,
        }),
      ],
      [
        [() => {}, "Please answer: Tags"],
        [() => check("a"), "Select at least 2 for Tags"],
        [
          () => {
            check("b");
            check("c");
          },
          "Select at most 2 for Tags",
        ],
        [() => check("c"), { tags: ["a", "b"] }],
      ],
    ],
    ["number", [q({ field_key: "qty", kind: "number" })], [[() => typeNumber("3.5"), { qty: 3.5 }]]],
    ["empty optional number", [q({ field_key: "qty", kind: "number" })], [[() => {}, {}]]],
    [
      "required number",
      [q({ field_key: "qty", title: "Qty", kind: "number", required: true })],
      [[() => {}, "Please answer: Qty"]],
    ],
    [
      "number range",
      [q({ field_key: "qty", title: "Qty", kind: "number", minimum: 1, maximum: 5 })],
      [
        [() => typeNumber("0"), "Qty must be at least 1"],
        [() => typeNumber("9"), "Qty must be at most 5"],
        [() => typeNumber("5"), { qty: 5 }],
      ],
    ],
    [
      "integer",
      [q({ field_key: "count", title: "Count", kind: "integer" })],
      [
        [() => typeNumber("2.5"), "Count must be a whole number"],
        [() => typeNumber("4"), { count: 4 }],
      ],
    ],
    ["unanswered yes/no", [q({ field_key: "agree", kind: "boolean" })], [[() => {}, {}]]],
    ["cleared yes/no", [q({ field_key: "agree", kind: "boolean", default: true })], [[clearAnswer, {}]]],
    [
      "required yes/no",
      [q({ field_key: "agree", title: "Agree?", kind: "boolean", required: true })],
      [
        [() => {}, "Please answer: Agree?"],
        [() => radio(/No/), { agree: false }],
      ],
    ],
    [
      "required yes/no cleared for Other",
      [
        q({ field_key: "agree", kind: "boolean", required: true, default: true }),
        q({ field_key: "agree__other", title: "Other", other_for: "agree" }),
      ],
      [
        [
          () => {
            clearAnswer();
            type("later");
          },
          { agree__other: "later" },
        ],
      ],
    ],
    [
      "Other alone answers a required choice",
      [
        q({ field_key: "color", title: "Color", kind: "single_select", options: COLORS, required: true }),
        q({ field_key: "color__other", title: "Other", other_for: "color" }),
      ],
      [
        [() => type("  "), "Please answer: Color"],
        [
          () => {
            type("teal");
            radio(/green/);
            clearAnswer();
          },
          { color__other: "teal" },
        ],
      ],
    ],
    [
      "a _custom box does not replace a required pick",
      [
        q({ field_key: "color", title: "Color", kind: "single_select", options: COLORS, required: true }),
        q({ field_key: "color_custom", title: "Other", other_for: "color" }),
      ],
      [
        [() => type("teal"), "Please answer: Color"],
        [
          () => {
            radio(/green/);
            clearAnswer();
          },
          "Please answer: Color",
        ],
        [() => radio(/green/), { color: "green", color_custom: "teal" }],
      ],
    ],
    [
      "every kind in one form",
      [
        q({ field_key: "name", title: "Name" }),
        q({ field_key: "color", title: "Color", kind: "single_select", options: [{ value: "blue", label: "blue" }] }),
        q({ field_key: "tags", title: "Tags", kind: "multi_select", options: [{ value: "x", label: "x" }] }),
        q({ field_key: "qty", title: "Qty", kind: "number" }),
        q({ field_key: "agree", title: "Agree", kind: "boolean" }),
      ],
      [
        [
          () => {
            type("Grace");
            radio(/blue/);
            check("x");
            typeNumber("2");
            radio(/Yes/);
          },
          { name: "Grace", color: "blue", tags: ["x"], qty: 2, agree: true },
        ],
      ],
    ],
  ])("%s", (_label, questions, steps) => {
    const onResolve = renderCard(questions);
    for (const [act, expected] of steps) {
      act();
      submit();
      if (typeof expected === "string") {
        expect(screen.getByText(expected)).toBeTruthy();
        expect(onResolve).not.toHaveBeenCalled();
      } else {
        expect(onResolve).toHaveBeenCalledWith({ action: "accept", answers: expected });
      }
    }
  });

  it("seeds defaults across kinds and omits empty optional answers", () => {
    const onResolve = renderCard([
      q({ field_key: "seeded", default: "preset" }),
      q({ field_key: "blank" }),
      q({ field_key: "color", kind: "single_select", options: COLORS, default: "green" }),
      q({ field_key: "tags", kind: "multi_select", options: TAGS, default: ["a", "c"] }),
      q({ field_key: "qty", kind: "number", default: 7 }),
      q({ field_key: "on", title: "On", kind: "boolean", default: true }),
    ]);
    expect((screen.getAllByPlaceholderText("Type your answer")[0] as HTMLInputElement).value).toBe("preset");
    expect((screen.getByRole("radio", { name: "green" }) as HTMLInputElement).checked).toBe(true);
    // Only the yes/no offers it: the single choice has no Other box.
    expect(screen.getAllByRole("button", { name: "Clear answer" })).toHaveLength(1);
    expect((screen.getByRole("checkbox", { name: "c" }) as HTMLInputElement).checked).toBe(true);
    expect((screen.getByPlaceholderText("Enter a number") as HTMLInputElement).value).toBe("7");
    expect((screen.getByRole("radio", { name: "Yes" }) as HTMLInputElement).checked).toBe(true);
    submit();
    expect(onResolve).toHaveBeenCalledWith({
      action: "accept",
      answers: { seeded: "preset", color: "green", tags: ["a", "c"], qty: 7, on: true },
    });
  });

  it.each([
    ["Skip", "decline"],
    ["Cancel", "cancel"],
  ])("%s resolves with %s", (button, action) => {
    const onResolve = renderCard([q({ field_key: "q" })]);
    fireEvent.click(screen.getByRole("button", { name: button }));
    expect(onResolve).toHaveBeenCalledWith({ action });
  });
});

describe("AskUserQuestionCard rendering", () => {
  it("inserts a newline on Shift+Enter in the free-text textarea instead of submitting", () => {
    const onResolve = renderCard([q({ field_key: "name" })]);
    const textarea = screen.getByPlaceholderText("Type your answer");
    expect(fireEvent.keyDown(textarea, { key: "Enter", shiftKey: true })).toBe(true);
    expect(onResolve).not.toHaveBeenCalled();
  });
});
