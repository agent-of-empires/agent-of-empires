import { describe, expect, it } from "vitest";

import type { CreateStage } from "../../lib/types";
import { agentsView, initialData, reducer, type Action, type WizardData, type WizardState } from "./wizardReducer";

function makeState(data: Partial<WizardData> = {}, servedProfile = ""): WizardState {
  return {
    data: { ...initialData, ...data },
    servedProfile,
    isSubmitting: false,
    error: null,
    failure: null,
    agents: [],
    agentsStatus: "ready",
    agentsFor: null,
    agentsProject: null,
    groups: [],
    groupsFor: null,
    profiles: [],
    dockerAvailable: false,
    dockerRuntimeName: null,
    dockerChecked: false,
  };
}

const set = (field: string, value: unknown): Action => ({ type: "SET_FIELD", field, value });
const defaults = (over: Partial<Extract<Action, { type: "APPLY_PROFILE_DEFAULTS" }>> = {}): Action => ({
  type: "APPLY_PROFILE_DEFAULTS",
  yoloMode: false,
  sandboxEnabled: false,
  worktreeEnabled: false,
  workspaceByDefault: false,
  tool: "claude",
  extraEnv: [],
  skipIfDirty: true,
  ...over,
});
const run = (state: WizardState, ...actions: Action[]) => actions.reduce(reducer, state);

describe("APPLY_PROFILE_DEFAULTS", () => {
  it("seeds profile defaults and clears profileDirty", () => {
    const next = reducer(
      makeState(),
      defaults({
        yoloMode: true,
        sandboxEnabled: true,
        worktreeEnabled: true,
        extraEnv: ["FOO=1", "BAR=baz"],
      }),
    );
    expect(next.data).toMatchObject({
      yoloMode: true,
      sandboxEnabled: true,
      useWorktree: true,
      tool: "claude",
      extraEnv: ["FOO=1", "BAR=baz"],
      profileDirty: false,
    });
  });

  it("a late skipIfDirty apply that names the edited fields seeds the rest of the profile", () => {
    const seeded = { tool: "codex", extraEnv: ["A=1"], agentModel: "gpt", agentEffort: "high", yoloMode: false };
    const yolo = reducer(makeState(), set("yoloMode", true));
    expect(reducer(yolo, defaults({ ...seeded, edited: ["yoloMode"] })).data).toMatchObject({
      yoloMode: true,
      tool: "codex",
      extraEnv: ["A=1"],
      agentModel: "gpt",
      agentEffort: "high",
      profileDirty: true,
    });
    // A chosen agent keeps its own model; the profile's describes another agent.
    const agent = reducer(reducer(makeState(), set("tool", "opencode")), set("agentModel", "mine"));
    expect(reducer(agent, defaults({ ...seeded, yoloMode: true, edited: ["tool", "agentModel"] })).data).toMatchObject({
      yoloMode: true,
      tool: "opencode",
      extraEnv: ["A=1"],
      agentModel: "mine",
      agentEffort: "",
    });
  });

  it("a late skipIfDirty apply keeps a manual worktree toggle", () => {
    const edited = reducer(makeState(), set("useWorktree", true));
    expect(edited.data).toMatchObject({ profileDirty: true, worktreeDirty: true });
    const late = reducer(edited, defaults({ worktreeEnabled: false }));
    expect(late.data).toMatchObject({ useWorktree: true, profileWorktreeDefault: false });
  });

  it("applies over dirty edits for the confirmed picker path", () => {
    const next = reducer(
      makeState({ profile: "team", profileDirty: true }),
      defaults({ yoloMode: true, skipIfDirty: undefined }),
    );
    expect(next.data.yoloMode).toBe(true);
    expect(next.data.profileDirty).toBe(false);
  });

  // #3517: the configured view seeds past other dirty fields; a hand-set view survives mount-time
  // seeding but not a confirmed profile change; an import stays structured.
  it.each([
    ["clean", {}, [], defaults({ profileStructuredDefault: false }), false],
    ["dirty yoloMode", {}, [set("yoloMode", true)], defaults({ profileStructuredDefault: false }), false],
    ["hand-set view", {}, [set("useStructuredView", true)], defaults({ profileStructuredDefault: false }), true],
    [
      "confirmed profile change",
      {},
      [set("useStructuredView", true), { type: "RESET_STRUCTURED_VIEW_DIRTY" }],
      defaults({ profileStructuredDefault: false, skipIfDirty: undefined }),
      false,
    ],
    [
      "view edited after confirmed profile selection",
      {},
      [set("useStructuredView", false), { type: "RESET_STRUCTURED_VIEW_DIRTY" }, set("useStructuredView", true)],
      defaults({ profileStructuredDefault: false, skipIfDirty: undefined }),
      true,
    ],
    ["import", { importAcpSessionId: "abc" }, [], defaults({ profileStructuredDefault: false }), true],
    [
      "off outranks a hand-set view",
      {},
      [set("useStructuredView", true)],
      defaults({ profileStructuredDefault: false, structuredViewOffered: false }),
      false,
    ],
  ] as const)("seeds the configured view: %s", (_, data, edits, seed, view) => {
    expect(run(makeState(data), ...edits, seed).data.useStructuredView).toBe(view);
  });
});

describe("acp.structured_view_agents", () => {
  const seeded = (over: Partial<Extract<Action, { type: "APPLY_PROFILE_DEFAULTS" }>> = {}) =>
    defaults({ profileStructuredDefault: false, structuredViewAgents: ["codex"], tool: "claude", ...over });

  it("opens a listed Agent structured and leaves the others at the profile default", () => {
    const initial = reducer(makeState(), seeded());
    expect(initial.data.useStructuredView).toBe(false);
    expect(reducer(initial, set("tool", "codex")).data.useStructuredView).toBe(true);
    expect(reducer(reducer(initial, set("tool", "codex")), set("tool", "claude")).data.useStructuredView).toBe(false);
  });

  it("leaves a hand-set view alone when the Agent changes", () => {
    const initial = reducer(reducer(makeState(), seeded()), set("useStructuredView", true));
    expect(reducer(initial, set("tool", "claude")).data.useStructuredView).toBe(true);
  });
});

describe("leaving an import under structured_view off", () => {
  // An import deliberately holds structured while the toggle is hidden; ending it must not leak that.
  it.each([
    ["another project", set("path", "/other")],
    ["Scratch", set("scratch", true)],
  ])("clears the structured choice when moving to %s", (_, edit) => {
    const importing = makeState({
      importAcpSessionId: "abc",
      useStructuredView: true,
      structuredViewOffered: false,
    });
    const next = reducer(importing, edit);
    expect(next.data.importAcpSessionId).toBe("");
    expect(next.data.useStructuredView).toBe(false);
  });
});

describe("SET_FIELD mutual exclusion", () => {
  it("switching agent drops the previous agent's seeded model and effort", () => {
    const seeded = makeState({ tool: "pi", agentModel: "p/m", agentEffort: "high" });
    expect(reducer(seeded, set("tool", "claude")).data).toMatchObject({
      tool: "claude",
      agentModel: "",
      agentEffort: "",
    });
    expect(reducer(seeded, set("tool", "pi")).data).toMatchObject({
      agentModel: "p/m",
      agentEffort: "high",
    });
  });

  it("enabling scratch clears path sources, worktree, import id and a stale non-repo probe", () => {
    const seeded = makeState({
      path: "/old",
      extraRepoPaths: ["/a", "/b"],
      useWorktree: true,
      importAcpSessionId: "abc",
      pathIsGitRepo: false,
    });
    expect(reducer(seeded, set("scratch", true)).data).toMatchObject({
      scratch: true,
      path: "",
      extraRepoPaths: [],
      useWorktree: false,
      importAcpSessionId: "",
      pathIsGitRepo: true,
    });
  });

  it("adding extra repos turns attach-existing off, removing them leaves it alone", () => {
    const attached = makeState({
      attachExisting: true,
      worktreeBranch: "feat/x",
      worktreeBranchDirty: true,
    });
    expect(reducer(attached, set("extraRepoPaths", ["/lib"])).data).toMatchObject({
      attachExisting: false,
      worktreeBranch: "",
      worktreeBranchDirty: false,
    });
    expect(reducer(attached, set("extraRepoPaths", [])).data.attachExisting).toBe(true);
    const creating = makeState({ worktreeBranch: "mine", worktreeBranchDirty: true });
    expect(reducer(creating, set("extraRepoPaths", ["/lib"])).data.worktreeBranch).toBe("mine");
  });

  it("a non-repo probe forces worktree off, and a new path resets the probe optimistically", () => {
    const nonRepo = run(makeState(), set("useWorktree", true), set("pathIsGitRepo", false));
    expect(nonRepo.data.useWorktree).toBe(false);
    expect(reducer(nonRepo, set("path", "/repo")).data.pathIsGitRepo).toBe(true);
  });
});

it("mirrors the title into the branch until the branch is edited, even to empty", () => {
  const mirrored = reducer(makeState(), set("title", "Fix login"));
  expect(mirrored.data.worktreeBranch).toBe("fix-login");
  const cleared = run(mirrored, set("worktreeBranch", ""), set("title", "Other"));
  expect(cleared.data).toMatchObject({ worktreeBranch: "", worktreeBranchDirty: true });
});

describe("SEED_PROJECT_OVERRIDES", () => {
  const seed = (override: boolean | undefined): Action => ({
    type: "SEED_PROJECT_OVERRIDES",
    overrides: override === undefined ? undefined : { worktree_enabled: override },
  });

  it("applies an override and reverts to the profile default without one", () => {
    const overridden = run(makeState(), defaults({ worktreeEnabled: false }), seed(true));
    expect(overridden.data.useWorktree).toBe(true);
    expect(reducer(overridden, seed(undefined)).data.useWorktree).toBe(false);
  });

  it("outranks a late profile-defaults response", () => {
    const late = run(makeState(), seed(true), defaults({ worktreeEnabled: false }));
    expect(late.data).toMatchObject({ useWorktree: true, profileWorktreeDefault: false });
  });

  it("does not clobber a manual worktree toggle, but does apply after an unrelated edit", () => {
    expect(run(makeState(), set("useWorktree", true), seed(undefined)).data.useWorktree).toBe(true);
    const toolChanged = reducer(makeState(), set("tool", "codex"));
    expect(toolChanged.data.worktreeDirty).toBe(false);
    expect(reducer(toolChanged, seed(true)).data.useWorktree).toBe(true);
  });

  it("drops a path-scoped seed once the selected path has changed", () => {
    const state = makeState({ path: "/repo/b" });
    const seedFor = (path: string): Action => ({
      type: "SEED_PROJECT_OVERRIDES",
      overrides: { worktree_enabled: true },
      path,
    });
    expect(reducer(state, seedFor("/repo/a"))).toBe(state);
    expect(reducer(state, seedFor("/repo/b")).data.useWorktree).toBe(true);
    // A trailing slash does not make a different project.
    expect(reducer(state, seedFor("/repo/b/")).data.useWorktree).toBe(true);
    expect(reducer(makeState({ path: "/repo/b/" }), seedFor("/repo/b")).data.useWorktree).toBe(true);
  });
});

describe("tool ownership across profile loads", () => {
  it("keeps a prefilled agent when the project's own arrives after it", () => {
    // `initialWizardData` marks a prefilled agent as a direct choice.
    const prefilled = makeState({ tool: "opencode", baseTool: "opencode", toolDirty: true });
    const seeded = reducer(prefilled, {
      type: "SEED_PROJECT_OVERRIDES",
      overrides: { default_tool: "codex" },
    });
    expect(seeded.data).toMatchObject({ tool: "opencode", projectToolOverride: "codex" });
    expect(reducer(seeded, defaults({ tool: "claude" })).data.tool).toBe("opencode");
  });

  it("drops a project's agent the list that arrives afterwards does not offer", () => {
    const state = makeState({ tool: "codex", baseTool: "ghost", projectToolOverride: "codex" });
    const claude = { name: "claude" } as WizardState["agents"][number];
    const loaded = reducer(state, {
      type: "SET_AGENTS",
      agents: [claude],
      agentsFor: "",
      agentsProject: "",
    });
    expect(loaded.data).toMatchObject({
      tool: "claude",
      baseTool: "claude",
      projectToolOverride: undefined,
    });
    expect(reducer(loaded, { type: "SEED_PROJECT_OVERRIDES", overrides: undefined }).data.tool).toBe("claude");
  });
});

describe("native import defaults", () => {
  it.each([true, false])("clears host-incompatible state and ignores late defaults (skipIfDirty %s)", (skipIfDirty) => {
    const imported = run(
      makeState({
        path: "/repo",
        scratch: true,
        useWorktree: true,
        sandboxEnabled: true,
        attachExisting: true,
        extraRepoPaths: ["/other"],
        repoBases: { "/other": "main" },
        worktreeBranch: "feature",
        baseBranch: "main",
        projectWorktreeOverride: true,
        projectSandboxOverride: true,
      }),
      set("importAcpSessionId", "native"),
    );
    const late = run(
      imported,
      {
        type: "SEED_PROJECT_OVERRIDES",
        path: "/repo",
        overrides: { worktree_enabled: true, sandbox_enabled: true },
      },
      defaults({ sandboxEnabled: true, worktreeEnabled: true, skipIfDirty }),
      set("title", "Imported title"),
    );
    expect(late.data).toMatchObject({
      importAcpSessionId: "native",
      scratch: false,
      useWorktree: false,
      sandboxEnabled: false,
      attachExisting: false,
      extraRepoPaths: [],
      repoBases: {},
      worktreeBranch: "",
      baseBranch: "",
      projectWorktreeOverride: undefined,
      projectSandboxOverride: undefined,
    });
  });
});

describe("SEED_PROJECT_OVERRIDES sandbox", () => {
  const seed = (sandbox: boolean | undefined): Action => ({
    type: "SEED_PROJECT_OVERRIDES",
    overrides: sandbox === undefined ? undefined : { sandbox_enabled: sandbox },
  });

  it("applies an override and reverts to the profile default without one", () => {
    const overridden = run(makeState(), defaults({ sandboxEnabled: false }), seed(true));
    expect(overridden.data.sandboxEnabled).toBe(true);
    expect(reducer(overridden, seed(undefined)).data.sandboxEnabled).toBe(false);
    const forcedOff = run(makeState(), defaults({ sandboxEnabled: true }), seed(false));
    expect(forcedOff.data.sandboxEnabled).toBe(false);
  });

  it("outranks a profile-defaults response in either order", () => {
    const late = run(makeState(), seed(true), defaults({ sandboxEnabled: false }));
    expect(late.data).toMatchObject({ sandboxEnabled: true, profileSandboxDefault: false });
    const dirtyProfile = run(makeState(), set("tool", "codex"), seed(true), defaults({ sandboxEnabled: false }));
    expect(dirtyProfile.data).toMatchObject({ sandboxEnabled: true, profileSandboxDefault: false });
  });

  it("keeps a manual sandbox choice when late profile defaults arrive past other edits", () => {
    const manual = run(makeState(), seed(true), set("sandboxEnabled", false));
    const late = reducer(manual, defaults({ sandboxEnabled: true, skipIfDirty: true }));
    expect(late.data).toMatchObject({ sandboxEnabled: false, profileSandboxDefault: true });
  });

  it("does not clobber a manual sandbox toggle, but does apply after an unrelated edit", () => {
    expect(run(makeState(), set("sandboxEnabled", true), seed(false)).data.sandboxEnabled).toBe(true);
    const toolChanged = reducer(makeState(), set("tool", "codex"));
    expect(toolChanged.data.sandboxDirty).toBe(false);
    expect(reducer(toolChanged, seed(true)).data.sandboxEnabled).toBe(true);
  });

  it("drops the project's overrides when leaving it for scratch, so the next profile's default applies", () => {
    const off = run(makeState(), defaults({ sandboxEnabled: true, worktreeEnabled: true }), seed(false));
    expect(off.data.sandboxEnabled).toBe(false);

    const scratch = reducer(off, set("scratch", true));
    expect(scratch.data).toMatchObject({
      sandboxEnabled: true,
      projectSandboxOverride: undefined,
      projectWorktreeOverride: undefined,
    });
    const switched = reducer(scratch, defaults({ sandboxEnabled: true, skipIfDirty: false }));
    expect(switched.data.sandboxEnabled).toBe(true);
  });
});

describe("SEED_PROJECT_OVERRIDES agent", () => {
  const seed = (tool: string | undefined): Action => ({
    type: "SEED_PROJECT_OVERRIDES",
    overrides: tool === undefined ? undefined : { default_tool: tool },
  });

  it("applies the project's agent and reverts to the profile default without one", () => {
    const overridden = run(makeState(), defaults({ tool: "claude" }), seed("codex"));
    expect(overridden.data).toMatchObject({ tool: "codex", projectToolOverride: "codex" });
    expect(reducer(overridden, seed(undefined)).data.tool).toBe("claude");
  });

  it("clears another agent's model and effort when it changes the agent", () => {
    const seeded = reducer(
      makeState({ agentModel: "opus", agentEffort: "high" }),
      defaults({ tool: "claude", agentModel: "opus", agentEffort: "high" }),
    );
    expect(seeded.data).toMatchObject({ tool: "claude", agentModel: "opus", agentEffort: "high" });
    expect(reducer(seeded, seed("codex")).data).toMatchObject({ agentModel: "", agentEffort: "" });
  });

  it("keeps a hand-picked tool, but still applies after an unrelated edit", () => {
    const picked = run(makeState(), defaults({ tool: "claude" }), set("tool", "opencode"));
    expect(reducer(picked, seed("codex")).data.tool).toBe("opencode");
    const unrelated = run(makeState(), defaults({ tool: "claude" }), set("title", "Fix"));
    expect(reducer(unrelated, seed("codex")).data.tool).toBe("codex");
  });

  it("drops the project's agent when leaving it for scratch", () => {
    const project = run(makeState({ path: "/repo" }), defaults({ tool: "claude" }), seed("codex"));
    expect(project.data.tool).toBe("codex");
    expect(reducer(project, set("scratch", true)).data).toMatchObject({
      projectToolOverride: undefined,
      tool: "claude",
    });
    // A hand-picked agent is not the project's to drop.
    const picked = reducer(project, set("tool", "opencode"));
    expect(reducer(picked, set("scratch", true)).data.tool).toBe("opencode");
  });
});

describe("agent list per profile and project", () => {
  const claude = { name: "claude", acp_create_ready: false } as WizardState["agents"][number];
  const failed = (agentsFor: string, missing = false): Action => ({
    type: "AGENTS_FAILED",
    agentsFor,
    missing,
  });
  // Each row starts from a list loaded for alpha in /p. `ready` is the agent's acp_create_ready.
  it.each([
    ["alpha's list reads as itself for alpha", [], "alpha", "/p", "ready", 1, false],
    ["alpha's list is still loading for beta", [], "beta", "/p", "loading", 0, undefined],
    ["a failed load for beta drops alpha's list", [failed("beta")], "beta", "/p", "failed", 0, undefined],
    ["a missing beta drops alpha's list", [failed("beta", true)], "beta", "/p", "missing", 0, undefined],
    ["a failed refetch for alpha keeps alpha's list", [failed("alpha")], "alpha", "/q", "ready", 1, undefined],
    ["a missing alpha keeps alpha's list", [failed("alpha", true)], "alpha", "/p", "missing", 1, false],
    ["another project keeps the agents but not their readiness", [], "alpha", "/q", "ready", 1, undefined],
  ] as const)("%s", (_label, actions, profile, project, status, count, ready) => {
    const loaded = reducer(
      { ...makeState(), agentsStatus: "loading" },
      { type: "SET_AGENTS", agents: [claude], agentsFor: "alpha", agentsProject: "/p" },
    );
    const view = agentsView(actions.reduce<WizardState>(reducer, loaded), profile, project);
    expect(view.agentsStatus).toBe(status);
    expect(view.agents).toHaveLength(count);
    expect(view.agents[0]?.acp_create_ready).toBe(ready);
  });
});

describe("submit failures", () => {
  const failure = {
    code: "hook_failed",
    message: "m",
    stage: "running_hooks" as const,
    reference: "r",
  };
  it.each<[string, Action, Partial<WizardState>]>([
    ["a refused create is kept for the box", { type: "SUBMIT_FAILED", failure }, { failure, error: null }],
    ["a new Launch clears it", { type: "SUBMIT_START" }, { failure: null, isSubmitting: true }],
    ["a plain error replaces it", { type: "SUBMIT_ERROR", error: "e" }, { failure: null, error: "e" }],
  ])("%s", (_label, action, expected) => {
    const failed = reducer(makeState(), { type: "SUBMIT_FAILED", failure });
    expect(reducer(action.type === "SUBMIT_FAILED" ? makeState() : failed, action)).toMatchObject(expected);
  });

  const field = (name: string, value: unknown): Action => ({
    type: "SET_FIELD",
    field: name,
    value,
  });
  it.each<[string, string, CreateStage | null, Action, boolean]>([
    [
      "a new Project clears a missing Working directory",
      "working_dir_missing",
      null,
      field("path", "/elsewhere"),
      true,
    ],
    ["a new image clears a failed pull", "sandbox_image_pull_failed", null, field("sandboxImage", "img:2"), true],
    [
      "unchecking the pull clears a failed latest-image pull",
      "sandbox_image_update_failed",
      "pulling_image",
      field("pullLatestImage", false),
      true,
    ],
    ["unchecking the pull clears a pull refused as off", "pull_disabled", null, field("pullLatestImage", false), true],
    [
      "unchecking the pull clears a pull refused for an unlisted image",
      "unknown_image",
      null,
      field("pullLatestImage", false),
      true,
    ],
    [
      "the Sandbox turned off clears an unavailable runtime",
      "sandbox_unavailable",
      null,
      field("sandboxEnabled", false),
      true,
    ],
    [
      "a Profile that turns the Sandbox off clears an unavailable runtime",
      "sandbox_unavailable",
      null,
      defaults({ sandboxEnabled: false, skipIfDirty: false }),
      true,
    ],
    ["a new image leaves an unavailable runtime", "sandbox_unavailable", null, field("sandboxImage", "img:2"), false],
    [
      "the Sandbox leaves a missing Working directory",
      "working_dir_missing",
      null,
      field("sandboxEnabled", false),
      false,
    ],
    ["a new Project clears a failed hook", "hook_failed", null, field("path", "/elsewhere"), true],
    [
      "a new image clears a container that failed to start",
      "create_failed",
      "starting_container",
      field("sandboxImage", "img:2"),
      true,
    ],
    [
      "a new image leaves a create that failed while preparing",
      "create_failed",
      "preparing",
      field("sandboxImage", "img:2"),
      false,
    ],
  ])("%s", (_label, code, stage, action, cleared) => {
    const failure = { code, message: "m", stage, reference: "r" };
    const failed = reducer(makeState({ path: "/repo", sandboxEnabled: true, sandboxImage: "img:1" }), {
      type: "SUBMIT_FAILED",
      failure,
    });
    expect(reducer(failed, action).failure).toBe(cleared ? null : failure);
  });
});
