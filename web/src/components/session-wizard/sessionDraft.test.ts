// @vitest-environment jsdom

import { afterEach, expect, it } from "vitest";

import { clearDraft, loadDraft, saveDraft, SESSION_DRAFT_KEY } from "./sessionDraft";
import { initialData } from "./wizardReducer";

afterEach(() => localStorage.clear());

it("keeps environment values out of storage, saved or left by an older draft", () => {
  const data = {
    ...initialData,
    initialPrompt: "hi",
    extraEnv: ["API_KEY=secret"],
    hookEnv: ["TOKEN=x"],
  };
  saveDraft(data, ["initialPrompt", "extraEnv", "hookEnv"], null);
  expect(localStorage.getItem(SESSION_DRAFT_KEY)).not.toContain("secret");

  localStorage.setItem(
    SESSION_DRAFT_KEY,
    JSON.stringify([
      ["extraEnv", ["API_KEY=secret"]],
      ["yoloMode", true],
    ]),
  );
  expect(loadDraft().edits).toEqual([["yoloMode", true]]);
});

it("restores the agent before the model and effort chosen for it", () => {
  localStorage.setItem(
    SESSION_DRAFT_KEY,
    JSON.stringify([
      ["agentModel", "gpt-5"],
      ["initialPrompt", "go"],
      ["agentEffort", "high"],
      ["tool", "codex"],
    ]),
  );
  expect(loadDraft().edits.map(([field]) => field)).toEqual(["tool", "agentModel", "initialPrompt", "agentEffort"]);
});

it("clears only the draft a form owns", () => {
  const own = saveDraft({ ...initialData, initialPrompt: "mine" }, ["initialPrompt"], null);
  const newer = saveDraft({ ...initialData, initialPrompt: "newer" }, ["initialPrompt"], null);
  clearDraft(own);
  expect(localStorage.getItem(SESSION_DRAFT_KEY)).toBe(newer);
  // Closing with nothing edited leaves another form's draft too.
  saveDraft(initialData, [], null);
  expect(localStorage.getItem(SESSION_DRAFT_KEY)).toBe(newer);
  clearDraft(newer);
  expect(localStorage.getItem(SESSION_DRAFT_KEY)).toBeNull();
});
