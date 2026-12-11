import { describe, expect, it } from "vitest";
import { buildCreateRequest } from "./createRequest";
import { initialData, type WizardData } from "./wizardReducer";

describe("buildCreateRequest workspace", () => {
  it("sends workspace only for a new-branch worktree", () => {
    const cases: [Partial<WizardData>, boolean | undefined][] = [
      [{ useWorktree: true, useWorkspace: true }, true],
      [{ useWorktree: true, useWorkspace: false }, undefined],
      [{ useWorktree: true, useWorkspace: true, attachExisting: true }, undefined],
      [{ useWorktree: false, useWorkspace: true }, undefined],
      [{ scratch: true, useWorktree: true, useWorkspace: true }, undefined],
    ];
    for (const [over, want] of cases) {
      expect(buildCreateRequest({ ...initialData, ...over }, false).workspace, JSON.stringify(over)).toBe(want);
    }
  });
});

describe("buildCreateRequest pull_latest_image", () => {
  it("asks for the pull only for a Structured view Sandbox with the box checked", () => {
    const sandbox = { sandboxEnabled: true, useStructuredView: true };
    const cases: [Partial<WizardData>, boolean, boolean, true | undefined][] = [
      [sandbox, true, true, true],
      [sandbox, true, false, undefined],
      [{ ...sandbox, sandboxEnabled: false }, true, true, undefined],
      [{ ...sandbox, useStructuredView: false }, true, true, undefined],
      [sandbox, false, true, undefined],
    ];
    for (const [over, acpCapable, pull, want] of cases) {
      const body = buildCreateRequest({ ...initialData, ...over }, acpCapable, {
        pullLatest: pull,
      });
      expect(body.pull_latest_image, JSON.stringify({ over, acpCapable, pull })).toBe(want);
    }
  });
});

describe("buildCreateRequest issue_text", () => {
  it("sends the source text only when the toggle is on and the text is non-empty", () => {
    const cases: [boolean, string | undefined, string | undefined][] = [
      [true, "body", "body"],
      [false, "body", undefined],
      [true, "", undefined],
      [true, undefined, undefined],
    ];
    for (const [on, text, want] of cases) {
      const body = buildCreateRequest({ ...initialData, includeIssueText: on }, false, {
        issueText: text,
      });
      expect(body.issue_text, JSON.stringify({ on, text })).toBe(want);
    }
  });
});

describe("buildCreateRequest body", () => {
  const worktreeSandbox: Partial<WizardData> = {
    path: "/repo",
    title: "T",
    group: "g",
    yoloMode: true,
    useWorktree: true,
    worktreeBranch: " feat/x ",
    worktreeBranchDirty: true,
    baseBranch: " main ",
    sandboxEnabled: true,
    sandboxImage: "img:1",
    extraEnv: ["A=1", ""],
    hookEnv: ["", "H=2"],
    extraRepoPaths: ["/a", "/b"],
    repoBases: { "/a": " dev ", "/b": " " },
    commandOverride: "cmd",
    agentModel: "m",
    agentEffort: "high",
    profile: "p",
  };

  it("builds the full body for a structured new-worktree create", () => {
    expect(
      buildCreateRequest({ ...initialData, ...worktreeSandbox }, true, {
        pullLatest: true,
      }),
    ).toEqual({
      path: "/repo",
      tool: "claude",
      title: "T",
      group: "g",
      yolo_mode: true,
      worktree_enabled: true,
      worktree_branch: "feat/x",
      create_new_branch: true,
      workspace: undefined,
      base_branch: "main",
      sandbox: true,
      sandbox_image: "img:1",
      pull_latest_image: true,
      extra_env: ["A=1"],
      hook_env: ["H=2"],
      extra_repo_paths: ["/a", "/b"],
      repo_bases: [{ repo: "/a", base_branch: "dev" }],
      extra_args: undefined,
      command_override: "cmd",
      custom_instruction: undefined,
      initial_prompt: undefined,
      issue_text: undefined,
      profile: "p",
      view: "structured",
      agent_model: "m",
      agent_effort: "high",
      scratch: undefined,
      skip_on_create: undefined,
      import_acp_session_id: undefined,
    });
  });

  it("omits fields the mode or inputs make meaningless", () => {
    const base = { ...initialData, ...worktreeSandbox };
    const cases: [string, Partial<WizardData>, boolean, (keyof ReturnType<typeof buildCreateRequest>)[]][] = [
      [
        "scratch drops path and extra repos",
        { scratch: true },
        true,
        ["worktree_branch", "base_branch", "extra_repo_paths", "repo_bases"],
      ],
      [
        "attach-existing drops worktree keys",
        { attachExisting: true, useWorkspace: true },
        true,
        ["base_branch", "workspace", "repo_bases"],
      ],
      ["empty hook_env", { hookEnv: ["", ""] }, true, ["hook_env"]],
      ["no sandbox drops sandbox keys", { sandboxEnabled: false }, true, ["sandbox_image", "extra_env", "hook_env"]],
      ["agent model and effort need structured", {}, false, ["agent_model", "agent_effort"]],
    ];
    for (const [name, over, acp, omitted] of cases) {
      const body = buildCreateRequest({ ...base, ...over }, acp);
      for (const k of omitted) expect(body[k], `${name}: ${k}`).toBeUndefined();
    }
    expect(buildCreateRequest({ ...base, scratch: true }, true).path).toBe("");
    expect(buildCreateRequest({ ...base, attachExisting: true }, true).create_new_branch).toBe(false);
    expect(buildCreateRequest({ ...base, repoBases: { "/a": " ", "/b": "" } }, true).repo_bases).toEqual([]);
    expect(buildCreateRequest({ ...base, hookEnv: [] }, false).view).toBe("terminal");
  });
});

describe("buildCreateRequest mcp_access", () => {
  it("sends a level only when the draft picked one", () => {
    const cases: [WizardData["mcpAccess"], string | undefined][] = [
      ["inherit", undefined],
      ["tree", "tree"],
      ["profile", "profile"],
      ["full", "full"],
    ];
    for (const [mcpAccess, want] of cases) {
      expect(buildCreateRequest({ ...initialData, mcpAccess }, false).mcp_access, mcpAccess).toBe(want);
    }
  });
});
