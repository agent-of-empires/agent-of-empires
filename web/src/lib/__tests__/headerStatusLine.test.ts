import { describe, expect, it } from "vitest";

import { headerStatusLine } from "../headerStatusLine";

describe("headerStatusLine", () => {
  it.each([
    ["Running reads as Working, with the branch", "Running", null, "feat/x", "Fix it", "Working · feat/x"],
    ["Waiting reads as Needs you", "Waiting", null, "feat/x", "Fix it", "Needs you · feat/x"],
    ["Idle keeps its word", "Idle", null, "feat/x", "Fix it", "Idle · feat/x"],
    ["other statuses keep theirs", "Error", null, "feat/x", "Fix it", "Error · feat/x"],
    ["no branch falls back to the project folder", "Running", null, null, "Fix it", "Working · aoe"],
    ["no branch and a title naming the folder shows the word alone", "Idle", null, null, "aoe", "Idle"],
    ["a view away from the agent names itself", "Running", "Files", "feat/x", "Fix it", "Files · feat/x"],
  ] as const)("%s", (_label, status, viewLabel, branch, title, line) => {
    expect(headerStatusLine({ status, viewLabel, branch, project: "aoe", title })).toBe(line);
  });
});
