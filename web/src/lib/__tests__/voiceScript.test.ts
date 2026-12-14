// @vitest-environment jsdom
import { describe, expect, it } from "vitest";

import type { ActivityRow } from "../../lib/acpTypes";
import { latestAgentReply, sentPromptIndex, speakableText, spokenReply, splitForSpeech } from "../voiceScript";

const at = "2026-12-11T10:00:00Z";

function row(id: string, kind: ActivityRow["kind"], text: string, extra: Partial<ActivityRow> = {}): ActivityRow {
  return { id, kind, text, at, ...extra };
}

describe("speakableText", () => {
  it.each<[string, string, string]>([
    ["fenced code", "Run this:\n```sh\ncargo build\n```\nThen check.", "Run this: Code omitted. Then check."],
    ["inline code path", "See `src/main.rs` for it.", "See a file path for it."],
    ["inline identifier", "Call `parseArgs` once.", "Call parseArgs once."],
    ["inline code with angle brackets", "Change `Vec<String>` to `Option<u8>`.", "Change Vec<String> to Option<u8>."],
    ["links", "Read [the docs](https://x.dev/a) now.", "Read the docs now."],
    ["bare urls", "Open https://x.dev/a when done.", "Open a link when done."],
    ["table", "Counts:\n| a | b |\n|---|---|\n| 1 | 2 |\nDone.", "Counts: Table omitted. Done."],
    ["headings and lists", "## Plan\n- first\n- second\n1. third", "Plan first second third"],
    ["emphasis", "A **bold** and *soft* claim.", "A bold and soft claim."],
    ["html", "Use <b>this</b> one.", "Use this one."],
    ["quotes", "> quoted line", "quoted line"],
    ["empty after filtering", "```\nonly code\n```", "Code omitted."],
    ["tilde fenced code", "Run this:\n~~~sh\ncargo build\n~~~\nDone.", "Run this: Code omitted. Done."],
    ["an unclosed fence", "Run this:\n```sh\ncargo build", "Run this: Code omitted."],
    ["a fence inside a blockquote", "> ```sh\n> cargo build\n> ```\nAfter.", "Code omitted. After."],
    [
      "an unclosed fence inside a blockquote",
      "> ```sh\n> cargo build\n\nImportant answer.",
      "Code omitted. Important answer.",
    ],
    ["literal markers inside a top-level fence", "```text\n> ```\ncargo build\n```\nAfter.", "Code omitted. After."],
    ["a fence inside a list item", "Steps:\n- ```sh\n  cargo build\n  ```\nDone.", "Steps: Code omitted. Done."],
    [
      "a fence inside a nested list item",
      "- Step\n  - Run:\n    ```sh\n    cargo build\n    ```\nDone.",
      "Step Run: Code omitted. Done.",
    ],
    [
      "a fence under a multi-digit list marker",
      "10. ```sh\n    cargo build\n    ```\n\nImportant answer.",
      "Code omitted.\n\nImportant answer.",
    ],
    [
      "a closing fence longer than its opener",
      "Before.\n```js\ncode\n````\nImportant answer.",
      "Before. Code omitted. Important answer.",
    ],
    [
      "a closer indented past the opener's own three spaces",
      "Before.\n   ```js\n   code\n    ```\nmore code\n   ```\nImportant answer.",
      "Before. Code omitted. Important answer.",
    ],
    [
      "a table without outer pipes",
      "Counts:\nName | Count\n--- | ---\nWidgets | 12\nDone.",
      "Counts: Table omitted. Done.",
    ],
    ["prose with a pipe", "Use a | b syntax.", "Use a | b syntax."],
  ])("%s", (_label, input, expected) => {
    expect(speakableText(input)).toBe(expected);
  });

  it("keeps blank-line paragraphs apart", () => {
    expect(speakableText("One line.\nAnother line.\n\nSecond paragraph.")).toBe(
      "One line. Another line.\n\nSecond paragraph.",
    );
  });
});

describe("splitForSpeech", () => {
  it("packs short sentences into one utterance", () => {
    expect(splitForSpeech("One. Two. Three.", 40)).toEqual(["One. Two. Three."]);
  });

  it("keeps paragraphs apart and splits once the budget is reached", () => {
    const text = "First sentence is here. Second sentence follows.\n\nA third paragraph.";
    expect(splitForSpeech(text, 30)).toEqual([
      "First sentence is here.",
      "Second sentence follows.",
      "A third paragraph.",
    ]);
  });

  it("hard-splits a sentence with no sentence break", () => {
    const chunks = splitForSpeech("word ".repeat(20).trim(), 24);
    expect(chunks.length).toBeGreaterThan(1);
    for (const chunk of chunks) expect(chunk.length).toBeLessThanOrEqual(24);
    expect(chunks.join(" ")).toBe("word ".repeat(20).trim());
  });
});

describe("spokenReply", () => {
  it("filters before chunking", () => {
    expect(spokenReply("```\ncode\n```\nThe build passed.")).toEqual(["Code omitted. The build passed."]);
  });
});

describe("latestAgentReply", () => {
  it("takes only the messages after the last user prompt", () => {
    const activity = [
      row("u1", "user_prompt", "older"),
      row("a1", "message", "Older answer."),
      row("u2", "user_prompt", "new"),
      row("a2", "message", "New ", { messageStart: true }),
      row("a3", "message", "answer."),
    ];
    expect(latestAgentReply(activity, 0)).toBe("New answer.");
  });

  it("starts a paragraph at a message start", () => {
    const activity = [
      row("u1", "user_prompt", "go"),
      row("a1", "message", "First."),
      row("a2", "message", "Second.", { messageStart: true }),
    ];
    expect(latestAgentReply(activity, 0)).toBe("First.\n\nSecond.");
  });

  it("ignores tool and thinking rows", () => {
    const activity = [
      row("u1", "user_prompt", "go"),
      row("t1", "thinking", "hmm"),
      row("c1", "tool_start", ""),
      row("a1", "message", "Done."),
    ];
    expect(latestAgentReply(activity, 0)).toBe("Done.");
  });

  it("returns null when the window holds only the prompt", () => {
    const activity = [row("u1", "user_prompt", "go")];
    expect(latestAgentReply(activity, 0)).toBeNull();
  });

  it("ignores rows before the window", () => {
    const activity = [row("a1", "message", "Old."), row("u2", "user_prompt", "go"), row("a2", "message", "New.")];
    expect(latestAgentReply(activity, 1)).toBe("New.");
  });

  it("keeps the boundary of an empty message opener", () => {
    const activity = [
      row("u1", "user_prompt", "go"),
      row("a1", "message", "First.", { messageStart: true }),
      row("a2", "message", "", { messageStart: true }),
      row("a3", "message", "Second."),
    ];
    expect(latestAgentReply(activity, 0)).toBe("First.\n\nSecond.");
  });
});

describe("sentPromptIndex", () => {
  it("finds the command once it lands in the transcript", () => {
    const activity = [row("u1", "user_prompt", "run the tests")];
    expect(sentPromptIndex(activity, 0, "u1")).toBe(0);
  });

  it("finds a queued command whose text was edited before it ran", () => {
    // The daemon keeps the id when an edit rewrites a queued row, so the words no
    // longer say what was sent while the row is still this command's.
    const activity = [row("u1", "user_prompt", "run the tests and report the count")];
    expect(sentPromptIndex(activity, 0, "u1")).toBe(0);
  });

  it("ignores another client's prompt carrying the same words", () => {
    const activity = [row("u2", "user_prompt", "run the tests")];
    expect(sentPromptIndex(activity, 0, "u1")).toBeNull();
  });

  it("ignores an identical prompt from an earlier turn", () => {
    const activity = [row("u1", "user_prompt", "run the tests"), row("a1", "message", "Old.")];
    expect(sentPromptIndex(activity, 2, "u1")).toBeNull();
  });

  it("matches a command drained into a combined prompt", () => {
    const activity = [row("q1", "user_prompt", "first ask\n\nrun the tests", { mergedPromptIds: ["q2", "u1"] })];
    expect(sentPromptIndex(activity, 0, "u1")).toBe(0);
  });
});
