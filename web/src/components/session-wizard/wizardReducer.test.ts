import { describe, expect, it } from "vitest";
import type { AgentInfo } from "../../lib/types";
import {
  agentMissing,
  agentsView,
  initialData,
  reducer,
  type Action,
  type WizardData,
  type WizardState,
} from "./wizardReducer";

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
  modelTool: over.modelTool ?? over.tool ?? "claude",
});
const run = (state: WizardState, ...actions: Action[]) => actions.reduce(reducer, state);

it("keeps the sandbox selected under a required policy, including late defaults and direct edits", () => {
  const state = run(
    makeState(),
    { type: "SET_SANDBOX_REQUIRED", required: true },
    defaults({ sandboxEnabled: false }),
    set("sandboxEnabled", false),
  );
  expect(state.data.sandboxEnabled).toBe(true);
  expect(
    run(state, { type: "SET_SANDBOX_REQUIRED", required: false }, set("sandboxEnabled", false)).data.sandboxEnabled,
  ).toBe(false);
});

it("drops an import picked before the sandbox requirement arrived", () => {
  const picked = run(makeState(), set("path", "/repo"), set("importAcpSessionId", "713b"));
  expect(picked.data.importAcpSessionId).toBe("713b");
  expect(reducer(picked, { type: "SET_SANDBOX_REQUIRED", required: true }).data).toMatchObject({
    importAcpSessionId: "",
    path: "",
    sandboxEnabled: true,
  });
});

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

  it("opens a worker-only Agent structured until a command override", () => {
    const listed = [{ name: "worker", kind: "custom", installed: true, worker_only: true } as AgentInfo];
    const state = run(
      makeState(
        { tool: "worker", profileStructuredDefault: false, structuredViewOffered: true, useStructuredView: false },
        "p",
      ),
      { type: "SET_AGENTS", agents: listed, agentsFor: "p", agentsProject: "" },
    );
    expect(state.data.useStructuredView).toBe(true);
    expect(reducer(state, set("commandOverride", "worker-cli")).data.useStructuredView).toBe(false);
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

describe("leaving an import restores the prefill or default", () => {
  it("restores a terminal prefill after Scratch", () => {
    const importing = run(
      makeState({
        tool: "claude",
        structuredViewDirty: true,
        useStructuredView: false,
        profileStructuredDefault: true,
        structuredViewOffered: true,
      }),
      set("importAcpSessionId", "abc"),
    );
    expect(importing.data.useStructuredView).toBe(true);
    expect(reducer(importing, set("scratch", true)).data.useStructuredView).toBe(false);
  });

  it("restores the Agent default after Scratch without a prefill", () => {
    const importing = run(
      makeState({
        tool: "claude",
        profileStructuredDefault: false,
        structuredViewOffered: true,
      }),
      set("importAcpSessionId", "abc"),
    );
    expect(importing.data.useStructuredView).toBe(true);
    expect(reducer(importing, set("scratch", true)).data.useStructuredView).toBe(false);
  });

  it("keeps an active import structured when its command override changes", () => {
    const importing = makeState({
      importAcpSessionId: "abc",
      tool: "worker",
      profileStructuredDefault: false,
      structuredViewOffered: true,
      useStructuredView: true,
      agentModel: "m",
      agentEffort: "high",
    });
    const next = reducer(importing, set("commandOverride", "worker-cli"));
    expect(next.data).toMatchObject({
      importAcpSessionId: "abc",
      useStructuredView: true,
      structuredViewDirty: false,
      agentModel: "m",
      agentEffort: "high",
    });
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

  it("leaves for scratch on the Daemon's default, whichever response arrives first", () => {
    const listed = ["opencode", "claude", "codex"].map(
      (name) => ({ name, kind: "builtin", installed: true, default: name === "claude" }) as AgentInfo,
    );
    const agents: Action = { type: "SET_AGENTS", agents: listed, agentsFor: "p", agentsProject: "" };
    const unset = defaults({ tool: "" });
    const orders = [
      [seed("codex"), agents, unset],
      [seed("codex"), unset, agents],
      [agents, seed("codex"), unset],
      [unset, seed("codex"), agents],
    ];
    for (const [i, order] of orders.entries()) {
      const project = run(makeState({ path: "/repo" }, "p"), ...order);
      expect(project.data.tool, `order ${i}`).toBe("codex");
      expect(reducer(project, set("scratch", true)).data.tool, `order ${i}`).toBe("claude");
    }
    const scratchFirst = [
      [seed("codex"), set("scratch", true), agents, unset],
      [seed("codex"), unset, set("scratch", true), agents],
    ];
    for (const [i, order] of scratchFirst.entries()) {
      expect(run(makeState({ path: "/repo" }, "p"), ...order).data.tool, `scratch first ${i}`).toBe("claude");
    }
    // Profile a names codex, which its list marks default; b names none, so its list's default applies.
    const aAgents: Action = {
      type: "SET_AGENTS",
      agents: listed.map((a) => ({ ...a, default: a.name === "codex" })),
      agentsFor: "a",
      agentsProject: "",
    };
    // b's settings carry the model of the form's current agent, which b's own default must not take.
    const bDefaults = defaults({ tool: "", skipIfDirty: false, agentModel: "current-model" });
    const bAgents: Action = { ...agents, agentsFor: "b" };
    const toBs = [
      [set("profile", "b"), bDefaults, bAgents],
      [set("profile", "b"), bAgents, bDefaults],
    ];
    const switches: [string, Partial<WizardData>, Action[], string][] = [
      ["list first", {}, [aAgents, defaults({ tool: "codex" })], "claude"],
      ["defaults first", {}, [defaults({ tool: "codex" }), aAgents], "claude"],
      ["manual pick", {}, [aAgents, defaults({ tool: "codex" }), set("tool", "opencode")], "opencode"],
      [
        "remembered",
        { baseTool: "opencode", rememberedTool: "opencode" },
        [aAgents, defaults({ tool: "codex" })],
        "opencode",
      ],
    ];
    for (const [name, data, setup, want] of switches) {
      const onA = run(makeState(data, "a"), ...setup);
      expect(onA.data.tool, name).toBe(name === "manual pick" ? "opencode" : "codex");
      for (const [i, toB] of toBs.entries()) {
        const onB = run(onA, ...toB).data;
        expect(onB.tool, `${name} ${i}`).toBe(want);
        if (want === "claude") expect(onB.agentModel, `${name} ${i}`).toBe("");
      }
    }
    // b moves the project to claude before its settings, read for the form's codex, arrive.
    const toProject = [set("profile", "b"), seed("claude"), { ...bDefaults, modelTool: "codex" } as Action];
    const onProject = run(makeState({ path: "/repo" }, "a"), aAgents, defaults({ tool: "codex" }), ...toProject);
    expect(onProject.data).toMatchObject({ tool: "claude", agentModel: "" });
  });

  it("keeps an agent the host lacks unless its plugin is missing, else falls back to the first listed", () => {
    const missing = { plugin_id: "acme.ghost", install_hint: "x" };
    const row = (name: string, over: Partial<AgentInfo> = {}) =>
      ({ name, kind: "builtin", installed: false, ...over }) as AgentInfo;
    const cases: [string, Partial<WizardData>, AgentInfo[], Partial<WizardData>][] = [
      [
        "a default only the sandbox image ships",
        { tool: "codex", profileToolDefault: "codex" },
        [row("claude", { installed: true }), row("codex")],
        { tool: "codex", profileToolDefault: "codex" },
      ],
      [
        "a default whose plugin is missing",
        { tool: "ghost", profileToolDefault: "ghost" },
        [row("ghost", { unavailable: missing }), row("claude", { installed: true })],
        { tool: "claude", profileToolDefault: "" },
      ],
      ["nothing installed", {}, [row("claude"), row("codex")], { tool: "claude" }],
      [
        "nothing launchable",
        { tool: "ghost", baseTool: "ghost" },
        [row("ghost", { unavailable: missing })],
        { tool: "" },
      ],
    ];
    for (const [name, data, agents, want] of cases) {
      const next = reducer(makeState(data, "p"), { type: "SET_AGENTS", agents, agentsFor: "p", agentsProject: "" });
      expect(next.data, name).toMatchObject(want);
    }
  });
});

describe("agentMissing", () => {
  const gone = { name: "claude", kind: "builtin", installed: false, acp_create_ready: false } as AgentInfo;
  const unavailable = { plugin_id: "p.claude", install_hint: "aoe plugin install p.claude" };
  it.each<[string, AgentInfo, string, boolean]>([
    ["not installed", gone, "/a", true],
    ["its plugin is what's missing, as an import can hold", { ...gone, unavailable }, "/a", false],
    ["the list is still another project's", gone, "/b", false],
  ])("%s", (_label, listed, project, missing) => {
    const state = { ...makeState(), agents: [listed], agentsFor: "p", agentsProject: "/a" };
    const { agents } = agentsView(state, "p", project);
    expect(agentMissing(agents[0], agents, { sandboxEnabled: false, commandOverride: undefined })).toBe(missing);
  });
});
