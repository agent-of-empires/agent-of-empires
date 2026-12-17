// @vitest-environment jsdom

import { afterEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";

import { ANSWER_DELAY_MS } from "../../dialogHooks";
import { tabStops } from "../../../hooks/useFocusTrap";
import { AgentExtensionDialog } from "../AgentExtensionDialog";
import { HooksTrustDialog } from "../HooksTrustDialog";
import { VolumeIgnoresGlobDialog } from "../VolumeIgnoresGlobDialog";
import type { VolumeIgnoresGlobPreview } from "../../../lib/api";

afterEach(cleanup);

const TWO_PATTERNS: VolumeIgnoresGlobPreview[] = [
  { pattern: "**/bin", matched_paths: ["/workspace/x/src/bin", "/workspace/x/tests/bin"] },
  { pattern: "**/obj", matched_paths: ["/workspace/x/src/obj"] },
];

function renderHooks(props: Partial<Parameters<typeof HooksTrustDialog>[0]> = {}) {
  const onConfirm = vi.fn();
  const onCancel = vi.fn();
  render(
    <HooksTrustDialog
      onCreate={["bash scripts/setup-worktree.sh", "cp .env.example .env"]}
      onLaunch={[]}
      onDestroy={[]}
      needsMcpTrust={false}
      mcpSummaries={[]}
      onConfirm={onConfirm}
      onCancel={onCancel}
      {...props}
    />,
  );
  return { onConfirm, onCancel };
}

function renderGlobs(props: Partial<Parameters<typeof VolumeIgnoresGlobDialog>[0]> = {}) {
  const onConfirm = vi.fn();
  const onCancel = vi.fn();
  render(<VolumeIgnoresGlobDialog globs={TWO_PATTERNS} onConfirm={onConfirm} onCancel={onCancel} {...props} />);
  return { onConfirm, onCancel };
}

describe.each([
  ["hooks-trust", renderHooks, "hooks-trust-list"],
  ["volume-ignores-glob", renderGlobs, "volume-ignores-glob-list"],
] as const)("%s dialog shell", (prefix, setup, innerTestId) => {
  it("Proceed and Enter confirm; Cancel, the backdrop, and Escape cancel, an inner click does not", () => {
    const { onConfirm, onCancel } = setup();
    fireEvent.click(screen.getByText("Cancel"));
    fireEvent.click(screen.getByTestId(`${prefix}-dialog`));
    fireEvent.click(screen.getByTestId(innerTestId));
    fireEvent.keyDown(document, { key: "Escape" });
    expect(onCancel).toHaveBeenCalledTimes(3);
    fireEvent.click(screen.getByTestId(`${prefix}-proceed`));
    expect(onConfirm).toHaveBeenCalledTimes(1);
    cleanup();
    const byEnter = setup();
    fireEvent.keyDown(document.body, { key: "Enter" });
    expect(byEnter.onConfirm).toHaveBeenCalledTimes(1);
  });

  it("re-enables Proceed when onConfirm rejects", async () => {
    setup({ onConfirm: vi.fn().mockRejectedValue(new Error("create failed")) });
    const proceed = screen.getByTestId(`${prefix}-proceed`) as HTMLButtonElement;
    fireEvent.click(proceed);
    await waitFor(() => expect(proceed.disabled).toBe(false));
  });
});

describe("HooksTrustDialog", () => {
  it("lists only non-empty hook groups", () => {
    renderHooks({ onLaunch: ["npm start"] });
    const list = screen.getByTestId("hooks-trust-list").textContent;
    for (const text of ["bash scripts/setup-worktree.sh", "cp .env.example .env", "on_launch", "npm start"]) {
      expect(list).toContain(text);
    }
    expect(list).not.toContain("on_destroy");
  });

  it.each([true, false])("mentions .mcp.json only when it needs trust (%s)", (needsMcpTrust) => {
    renderHooks({ needsMcpTrust });
    expect(screen.getByTestId("hooks-trust-dialog").textContent?.includes(".mcp.json")).toBe(needsMcpTrust);
  });
});

describe("VolumeIgnoresGlobDialog", () => {
  it.each([false, true])("confirms with dontShowAgain=%s", (tick) => {
    const { onConfirm } = renderGlobs();
    const checkbox = screen.getByTestId("volume-ignores-glob-dont-show-again");
    if (tick) fireEvent.click(checkbox);
    expect(checkbox.getAttribute("data-checked")).toBe(String(tick));
    fireEvent.click(screen.getByTestId("volume-ignores-glob-proceed"));
    expect(onConfirm).toHaveBeenCalledWith(tick);
  });

  it("draws the ticked checkmark in the on-brand label colour", () => {
    renderGlobs();
    const checkbox = screen.getByTestId("volume-ignores-glob-dont-show-again");
    fireEvent.click(checkbox);
    const mark = checkbox.querySelector("path")!;
    expect(mark.getAttribute("stroke")).toBe("currentColor");
    expect(mark.closest("span")!.classList).toContain("text-text-on-brand");
  });
});

describe("AgentExtensionDialog", () => {
  const PATH = "/home/user/.claude/extensions/session-id.js";

  function renderOffer(isUpdate = false) {
    let now = 1000;
    vi.spyOn(performance, "now").mockImplementation(() => now);
    const onInstall = vi.fn();
    const onSkip = vi.fn();
    render(
      <AgentExtensionDialog
        offer={{
          plugin_id: "acme.omp",
          plugin_version: "1.0.0",
          tool: "claude",
          display_name: "Claude",
          targets: [PATH],
          is_update: isUpdate,
        }}
        onInstall={onInstall}
        onSkip={onSkip}
      />,
    );
    return { onInstall, onSkip, wait: (ms: number) => (now += ms) };
  }
  const install = () => screen.getByTestId("agent-extension-proceed");
  const skip = () => screen.getByRole("button", { name: "Skip" });

  afterEach(() => vi.restoreAllMocks());

  it.each([
    ["Skip", () => fireEvent.click(skip()), "skip"],
    ["Install", () => fireEvent.click(install()), "install"],
    ["the backdrop", () => fireEvent.click(screen.getByTestId("agent-extension-dialog")), "skip"],
    ["Escape", () => fireEvent.keyDown(document.body, { key: "Escape" }), "skip"],
  ] as const)("takes %s as an answer only once it has been open for a moment", (_name, answer, as) => {
    const { onInstall, onSkip, wait } = renderOffer();
    wait(ANSWER_DELAY_MS - 1);
    answer();
    expect(onInstall).not.toHaveBeenCalled();
    expect(onSkip).not.toHaveBeenCalled();
    wait(ANSWER_DELAY_MS);
    answer();
    expect(onInstall).toHaveBeenCalledTimes(as === "install" ? 1 : 0);
    expect(onSkip).toHaveBeenCalledTimes(as === "skip" ? 1 : 0);
  });

  it("ignores a key held down since the form until it is let go", () => {
    const { onSkip, wait } = renderOffer();
    for (let held = 0; held < ANSWER_DELAY_MS * 2; held += 30) {
      wait(30);
      fireEvent.click(skip());
    }
    expect(onSkip).not.toHaveBeenCalled();
    wait(300);
    fireEvent.click(skip());
    expect(onSkip).toHaveBeenCalledTimes(1);
  });

  it.each(["Enter", "Escape"])("ignores the repeats of a held %s however long it has been open", (key) => {
    const { onSkip, wait } = renderOffer();
    wait(ANSWER_DELAY_MS * 10);
    // Not prevented, the keydown would click the focused Skip.
    expect(fireEvent.keyDown(skip(), { key, repeat: true })).toBe(false);
    expect(onSkip).not.toHaveBeenCalled();
  });

  it("starts on Skip, and Enter outside the buttons never installs", () => {
    const { onInstall, wait } = renderOffer();
    expect(document.activeElement).toBe(skip());
    wait(ANSWER_DELAY_MS);
    fireEvent.keyDown(document.body, { key: "Enter" });
    expect(onInstall).not.toHaveBeenCalled();
  });

  it("gives the file list a Tab stop, and holds focus while an answer is sent", () => {
    const { onSkip, wait } = renderOffer();
    const dialog = screen.getByTestId("agent-extension-dialog");
    expect(tabStops(dialog)).toEqual([screen.getByTestId("agent-extension-targets"), skip(), install()]);
    wait(ANSWER_DELAY_MS);
    fireEvent.click(skip());
    expect(onSkip).toHaveBeenCalledTimes(1);
    expect(document.activeElement).toBe(dialog);
  });

  it.each([
    [false, "does not ask again"],
    [true, "asks again when a later version changes them"],
  ])("says when AoE asks again (update %s)", (isUpdate, text) => {
    renderOffer(isUpdate);
    expect(screen.getByTestId("agent-extension-dialog").textContent).toContain(text);
  });
});
