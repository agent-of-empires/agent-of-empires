// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";

import {
  ConfigOptionSwitchFailedNotice,
  SessionConfigControls,
  type ModelDefaultTarget,
} from "./SessionConfigControls";
import type { AcpState, ConfigOptionDescriptor } from "../../lib/acpTypes";
import { toastBus, type ToastApi } from "../../lib/toastBus";

const defaults = vi.hoisted(() => ({ loadSessionModelDefault: vi.fn(), saveAgentModelDefault: vi.fn() }));
vi.mock("../../lib/agentModelDefault", () => defaults);
const NAMES: Record<string, string> = { claude: "Claude Code", codex: "Codex", cursor: "Cursor" };
vi.mock("../../lib/agentDisplayName", () => ({
  useAgentDisplayNames: () => (agent: string) => NAMES[agent] ?? agent,
}));

afterEach(() => {
  cleanup();
});

const option = (id: string, name: string, category: string, names: string[]): ConfigOptionDescriptor => ({
  id,
  name,
  category,
  current_value: names[0]!.toLowerCase().replace(/ /g, "_"),
  options: names.map((n) => ({ value: n.toLowerCase().replace(/ /g, "_"), name: n })),
});
const MODEL: ConfigOptionDescriptor = {
  ...option("model", "Model", "model", ["x"]),
  current_value: "claude-opus-4-7",
  options: [
    { value: "claude-opus-4-7", name: "Claude Opus 4.7" },
    { value: "claude-sonnet-4-6", name: "Claude Sonnet 4.6" },
  ],
};

function mount(
  configOptions: ConfigOptionDescriptor[],
  pendingConfigOption: AcpState["pendingConfigOption"] = null,
  onSetConfigOption = vi.fn(),
  provider?: { current?: string | null; pending?: string | null; onSet?: () => void },
) {
  const utils = render(
    <SessionConfigControls
      configOptions={configOptions}
      nativeAvailable
      pendingConfigOption={pendingConfigOption}
      onSetConfigOption={onSetConfigOption}
      provider={provider?.current ?? null}
      providerPending={provider?.pending ?? null}
      onSetProvider={provider?.onSet}
    />,
  );
  return { ...utils, onSetConfigOption };
}

const toggle = (id: string, name: string, current: "on" | "off"): ConfigOptionDescriptor => ({
  ...option(id, name, "model_config", ["On", "Off"]),
  current_value: current,
});
const FAST = toggle("fast", "Fast mode", "off");
const ULTRACODE = toggle("ultracode", "Ultracode", "on");

const byId = (id: string) => screen.queryByTestId(`config-option-${id}`);

describe("SessionConfigControls", () => {
  it("renders only on/off model_config options as switches that send the opposite value", () => {
    const notOnOff = option("tier", "Tier", "model_config", ["Standard", "Priority"]);
    const wrongCategory = { ...toggle("beta", "Beta", "off"), category: "future_category" };
    const { onSetConfigOption } = mount([MODEL, FAST, ULTRACODE, notOnOff, wrongCategory]);

    expect(screen.getAllByRole("switch").map((el) => el.getAttribute("aria-label"))).toEqual([
      "Fast mode",
      "Ultracode",
    ]);
    expect(screen.getByRole("switch", { name: "Fast mode" }).getAttribute("aria-checked")).toBe("false");
    expect(screen.getByRole("switch", { name: "Ultracode" }).getAttribute("aria-checked")).toBe("true");

    fireEvent.click(screen.getByRole("switch", { name: "Fast mode" }));
    fireEvent.click(screen.getByRole("switch", { name: "Ultracode" }));
    expect(onSetConfigOption.mock.calls).toEqual([
      ["fast", "on"],
      ["ultracode", "off"],
    ]);
  });

  it("filters by model name and provider/model id, sends the advertised value, and resets on reopen", () => {
    const models: ConfigOptionDescriptor = {
      ...MODEL,
      options: [
        ...MODEL.options,
        { value: "stepcode-openai/gpt-6.1-sol-sys-paygo", name: "GPT 6.1 Sol" },
        { value: "stepcode/deepseek-v4-flash-wandb", name: "DeepSeek V4 Flash" },
      ],
    };
    const { onSetConfigOption } = mount([models]);
    fireEvent.click(byId("model")!);
    const search = screen.getByRole("textbox", { name: "Search models" });
    for (const [query, values] of [
      ["sOnNeT", ["claude-sonnet-4-6"]],
      ["  STEPCODE-OPENAI   sol  ", ["stepcode-openai/gpt-6.1-sol-sys-paygo"]],
      ["deepseek-v4", ["stepcode/deepseek-v4-flash-wandb"]],
      ["no-such-model", []],
      ["   ", models.options.map((opt) => opt.value)],
    ] as const) {
      fireEvent.change(search, { target: { value: query } });
      const items = screen.queryAllByRole("menuitem");
      expect(items.map((item) => item.getAttribute("data-testid"))).toEqual(
        values.map((value) => `config-option-model-value-${value}`),
      );
      expect(screen.queryByRole("status") !== null).toBe(values.length === 0);
      expect(onSetConfigOption).not.toHaveBeenCalled();
    }
    fireEvent.change(search, { target: { value: "stepcode-openai" } });
    fireEvent.click(byId("model-value-stepcode-openai/gpt-6.1-sol-sys-paygo")!);
    expect(onSetConfigOption).toHaveBeenCalledExactlyOnceWith("model", "stepcode-openai/gpt-6.1-sol-sys-paygo");
    expect(byId("model")!.textContent).toContain("Claude Opus 4.7");
    fireEvent.click(byId("model")!);
    expect((screen.getByRole("textbox", { name: "Search models" }) as HTMLInputElement).value).toBe("");
    expect(screen.getAllByRole("menuitem")).toHaveLength(models.options.length);
  });

  it("withdraws native selectors and closes their menu while leaving provider management independent", () => {
    const onSetConfigOption = vi.fn();
    const onSetProvider = vi.fn();
    const props = {
      configOptions: [MODEL, option("effort", "Effort", "thought_level", ["Low", "High"]), FAST],
      pendingConfigOption: null,
      onSetConfigOption,
      provider: "api",
      onSetProvider,
    };
    const { rerender } = render(<SessionConfigControls {...props} nativeAvailable />);
    fireEvent.click(byId("model")!);
    expect(screen.getByRole("menu")).toBeTruthy();
    rerender(<SessionConfigControls {...props} nativeAvailable={false} />);
    expect(screen.queryByRole("menu")).toBeNull();
    expect(byId("model")!.hasAttribute("disabled")).toBe(true);
    expect(byId("effort-value-high")!.hasAttribute("disabled")).toBe(true);
    expect(byId("fast")!.hasAttribute("disabled")).toBe(true);
    fireEvent.click(byId("fast")!);
    fireEvent.click(byId("effort-value-high")!);
    expect(onSetConfigOption).not.toHaveBeenCalled();
    fireEvent.click(byId("aoe-provider")!);
    fireEvent.click(byId("aoe-provider-value-vertex")!);
    expect(onSetProvider).toHaveBeenCalledWith("vertex");
    // A sleeping agent takes a model or effort for its next start, and nothing else.
    rerender(<SessionConfigControls {...props} nativeAvailable={false} asleep />);
    expect(byId("model")!.hasAttribute("disabled")).toBe(false);
    expect(byId("fast")!.hasAttribute("disabled")).toBe(true);
    fireEvent.click(byId("effort-value-high")!);
    expect(onSetConfigOption).toHaveBeenCalledExactlyOnceWith("effort", "high");
  });
});

it("names every refused option in one notice, except a dismissed one", () => {
  const refused = (configId: string, value: string) => ({ configId, value, reason: "not offered", at: "" });
  const dismissed = { ...refused("mode", "plan"), dismissed: true };
  const failure = { ...refused("effort", "high"), earlier: [refused("model", "claude-sonnet-4-6"), dismissed] };
  render(<ConfigOptionSwitchFailedNotice failure={failure} configOptions={[MODEL]} onDismiss={vi.fn()} />);
  screen.getByText("effort could not switch to high");
  screen.getByText("Model could not switch to Claude Sonnet 4.6");
  expect(screen.queryByText(/^mode could not/)).toBeNull();
});

describe("provider picker", () => {
  it("keeps the picker closed until its pending request settles", () => {
    const onSet = vi.fn();
    const props = {
      configOptions: [],
      nativeAvailable: false,
      pendingConfigOption: null,
      onSetConfigOption: vi.fn(),
      provider: "api",
      onSetProvider: onSet,
    };
    const { rerender } = render(<SessionConfigControls {...props} providerPending="bedrock" />);
    expect(screen.getByTestId("config-option-aoe-provider").hasAttribute("disabled")).toBe(true);
    fireEvent.click(screen.getByTestId("config-option-aoe-provider"));
    expect(screen.queryByRole("menu")).toBeNull();
    expect(onSet).not.toHaveBeenCalled();
    rerender(<SessionConfigControls {...props} />);
    fireEvent.click(screen.getByTestId("config-option-aoe-provider"));
    fireEvent.click(screen.getByTestId("config-option-aoe-provider-value-vertex"));
    expect(onSet).toHaveBeenCalledWith("vertex");
  });
});

describe("model default", () => {
  const open = vi.fn();
  const target: ModelDefaultTarget = { sessionId: "s1", agent: "claude", open };
  const LABEL = "Default for new Claude Code Sessions in Structured view";
  const toasts = { infoAction: vi.fn(), error: vi.fn(), action: vi.fn() };
  let resolveLoad: (value: unknown) => void = () => {};

  async function mountWithDefault(loaded: unknown, extra: Partial<Parameters<typeof SessionConfigControls>[0]> = {}) {
    defaults.loadSessionModelDefault.mockReturnValue(new Promise((r) => (resolveLoad = r)));
    toastBus.handler = toasts as unknown as ToastApi;
    const view = render(
      <SessionConfigControls
        configOptions={[MODEL]}
        nativeAvailable
        pendingConfigOption={null}
        onSetConfigOption={vi.fn()}
        modelDefault={target}
        {...extra}
      />,
    );
    fireEvent.click(byId("model")!);
    // The route's profile and key for a `claude` Session, unless the case gives its own.
    const reply = loaded && typeof loaded === "object" ? { profile: "work", agent_key: "claude", ...loaded } : loaded;
    await act(async () => resolveLoad(reply));
    return view;
  }
  const item = () => screen.queryByRole("menuitemcheckbox", { name: LABEL });

  afterEach(() => {
    vi.clearAllMocks();
    toastBus.handler = null;
  });

  it.each([
    ["rejected", "Failed to save, please try again"],
    ["uncertain", "Could not confirm the save, please check the value"],
  ])("shows the save error and no confirmation when the save is %s", async (outcome, message) => {
    defaults.saveAgentModelDefault.mockResolvedValue(outcome);
    await mountWithDefault({ model: null, pinned: false });
    fireEvent.click(item()!);
    await waitFor(() => expect(toasts.error).toHaveBeenCalledWith(message));
    expect(toasts.infoAction).not.toHaveBeenCalled();
  });

  it("reloads for a new Agent while the menu is open, and saves for that Agent", async () => {
    const view = await mountWithDefault({ model: "claude-sonnet-4-6", pinned: false });
    defaults.loadSessionModelDefault.mockReturnValue(new Promise((r) => (resolveLoad = r)));
    view.rerender(
      <SessionConfigControls
        configOptions={[MODEL]}
        nativeAvailable
        pendingConfigOption={null}
        onSetConfigOption={vi.fn()}
        modelDefault={{ ...target, agent: "codex" }}
      />,
    );
    const codex = screen.getByRole("menuitemcheckbox", { name: "Default for new Codex Sessions in Structured view" });
    // Claude's loaded default must not carry over to Codex.
    expect(codex.getAttribute("aria-disabled")).toBe("true");
    expect(defaults.loadSessionModelDefault).toHaveBeenCalledTimes(2);
    defaults.saveAgentModelDefault.mockResolvedValue("committed");
    await act(async () => resolveLoad({ profile: "work", agent_key: "codex", model: "gpt-5", pinned: false }));
    await act(async () => fireEvent.click(codex));
    expect(defaults.saveAgentModelDefault).toHaveBeenCalledWith("work", "codex", "claude-opus-4-7");
  });

  // `corp-cursor` is detected as Cursor, so its spawn reads Cursor's default; the Daemon names that key.
  it("saves under the profile and Agent the Daemon names for the Session, and names that Agent", async () => {
    defaults.saveAgentModelDefault.mockResolvedValue("committed");
    await mountWithDefault(
      { profile: "team", agent_key: "cursor", model: null, pinned: false },
      { modelDefault: { ...target, agent: "corp-cursor" } },
    );
    const cursor = screen.getByRole("menuitemcheckbox", { name: "Default for new Cursor Sessions in Structured view" });
    fireEvent.click(cursor);
    expect(defaults.saveAgentModelDefault).toHaveBeenCalledWith("team", "cursor", "claude-opus-4-7");
    await waitFor(() =>
      expect(toasts.infoAction).toHaveBeenCalledWith(
        "Claude Opus 4.7 is now the default for new Cursor Sessions in Structured view",
        "Agent defaults ›",
        open,
      ),
    );
  });

  it("is reached with the arrow keys", async () => {
    await mountWithDefault({ model: null, pinned: false });
    // Up from the current model wraps to the last item, the default row, and Down wraps back.
    fireEvent.keyDown(screen.getByRole("menu"), { key: "ArrowUp" });
    expect(document.activeElement).toBe(item());
    fireEvent.keyDown(screen.getByRole("menu"), { key: "ArrowDown" });
    expect(document.activeElement).toBe(screen.getByRole("menuitem", { name: /Claude Opus 4.7/ }));
  });
});
