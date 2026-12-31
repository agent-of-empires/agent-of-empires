import { expect, it } from "vitest";

import { dictate, fixesIn, NOTHING_DICTATED } from "../speechFixes";

const PHRASES = ["pull request"];
const fixes = (spoken: string, sent: string, typedBefore = "") =>
  fixesIn(dictate(NOTHING_DICTATED, typedBefore, spoken, ""), sent, PHRASES).map(
    (fix) => `${fix.heard} > ${fix.wanted}`,
  );

it.each([
  ["Open a pool request for it", "Open a pull request for it", ["pool request > pull request"]],
  ["Draw it with rat a tooey please", "Draw it with Ratatui please", ["rat a tooey > Ratatui"]],
  ["Make a new work tree for it", "Make a new worktree for it", ["work tree > worktree"]],
  ["Push it to github now", "Push it to GitHub now", ["github > GitHub"]],
  ["Run it with clippie", "Run it with Clippy and fix all warnings", ["clippie > Clippy"]],
  ["Bump the sir day version", "Bump the serde version and test again", ["sir day > serde"]],
])("notices the fix in %j", (spoken, sent, expected) => {
  expect(fixes(spoken, sent)).toEqual(expected);
});

it.each([
  ["another word", "Please fix the login page today", "Please fix the login screen today"],
  ["a rewritten sentence", "Merge the demon branch when it is ready", "Leave our daemon alone until Monday morning"],
  ["another form", "Add a test for the button", "Add tests for the button"],
  ["a number", "Listen on port 8080 here", "Listen on port 8081 here"],
  ["a first capital and a comma", "then merge it now", "Then, merge it now"],
  ["a pasted key", "Use the token placeholder here", "Use the token plcehldr0123456789abcdef0123 here"],
  ["a sentence without spaces", "今日は天気がいいです", "今日は天気が良いです"],
  ["nothing", "Open a pull request", "Open a pull request"],
])("takes %s for no fix", (_, spoken, sent) => {
  expect(fixes(spoken, sent)).toEqual([]);
});

it("follows the words that were fixed, not the same ones elsewhere", () => {
  const settings = "job and check cron settings";
  const fixed = dictate(NOTHING_DICTATED, "", `Fix the crown ${settings}`, "");
  const longer = dictate(fixed, `Fix the cron ${settings} `, "please", "");
  expect(fixesIn(longer, `Fix the cron ${settings} please`, PHRASES)).toEqual([{ heard: "crown", wanted: "cron" }]);
  expect(fixesIn(longer, `Fix the crown ${settings} please`, PHRASES)).toEqual([]);
  const rest = "the latest changes, then review the pull request";
  expect(fixes(`Poool ${rest}`, `Pull ${rest}`)).toEqual(["Poool > Pull"]);
});

it("counts only words that dictation wrote, and fixes still there at Send", () => {
  expect(fixes("Then merge it", "Open a pull request. Then merge it", "Open a pool request. ")).toEqual([]);
  // Fixed, then dictated on.
  const first = dictate(NOTHING_DICTATED, "", "Open a pool request", "");
  const second = dictate(first, "Open a pull request ", "and rebase the work tree", "");
  const sent = (text: string) => fixesIn(second, text, PHRASES).map((fix) => fix.wanted);
  expect(sent("Open a pull request and rebase the worktree")).toEqual(["pull request", "worktree"]);
  expect(sent("Open a pool request and rebase the worktree")).toEqual(["worktree"]);
});
