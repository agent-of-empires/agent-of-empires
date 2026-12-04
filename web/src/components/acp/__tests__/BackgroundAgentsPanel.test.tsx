// @vitest-environment jsdom
import { act, fireEvent, render, renderHook, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import type {
  ActivityRow,
  BackgroundAgent,
  BackgroundShell,
  LifecycleRun,
  SubagentRecord,
  WorkflowRun,
} from "../../../lib/acpTypes";
import type * as AcpSessionHooks from "../../../hooks/useAcpSession";
import { applyEvent, applyReducedState, emptyAcpState } from "../../../lib/acpTypes";
import { currentControlSnapshot } from "../../../../tests/helpers/acpControlSnapshot";
import { writeClipboard } from "../../../lib/clipboard";
import { flushAsync, installAcpFakes, lastSocket, profileWrapper } from "../../../hooks/__tests__/acpHarness";

vi.mock("../../../lib/clipboard", () => ({ writeClipboard: vi.fn().mockResolvedValue(true) }));

// The panel reads the live list from the useAcpSession store; mock it so
// the test drives the rendering purely from a fixed agent list.
const agentsMock = vi.fn<() => BackgroundAgent[]>(() => []);
const tasksMock = vi.fn<() => string[]>(() => []);
const runsMock = vi.fn<() => Record<string, WorkflowRun>>(() => ({}));
const subagentsMock = vi.fn<() => SubagentRecord[]>(() => []);
const shellsMock = vi.fn<() => BackgroundShell[]>(() => []);
const lifecycleMock = vi.fn<() => LifecycleRun[]>(() => []);
const activityMock = vi.fn<() => ActivityRow[]>(() => []);
const taskOutputMock = vi.fn();
vi.mock("../../../lib/api", async (importActual) => ({
  ...(await importActual<typeof import("../../../lib/api")>()),
  fetchTaskOutput: (...args: unknown[]) => taskOutputMock(...args),
}));
vi.mock("../../../hooks/useAcpSession", () => ({
  useActivity: () => activityMock(),
  useBackgroundAgents: () => agentsMock(),
  useBackgroundShells: () => shellsMock(),
  useBackgroundTasks: () => tasksMock(),
  useLifecycleRuns: () => lifecycleMock(),
  useWorkflowRuns: () => runsMock(),
  useSubagents: () => subagentsMock(),
}));

import { BackgroundAgentsPanel } from "../BackgroundAgentsPanel";

function agent(over: Partial<BackgroundAgent> = {}): BackgroundAgent {
  return {
    agentId: "a1",
    toolCallId: "task-1",
    description: "Map backend lifecycle",
    prompt: "do the thing",
    model: "claude-opus-4-8",
    status: "running",
    startedAt: new Date(Date.now() - 5000).toISOString(),
    endedAt: null,
    toolCount: 3,
    tools: [],
    lastTool: "Read",
    lastText: "scanning files",
    result: null,
    warning: null,
    ...over,
  };
}

beforeEach(() => {
  shellsMock.mockReturnValue([]);
  lifecycleMock.mockReturnValue([]);
});

function shell(over: Partial<BackgroundShell> = {}): BackgroundShell {
  return { taskId: "bx1", command: "npm run dev", startedAt: null, endedAt: null, finished: false, ...over };
}

describe("BackgroundAgentsPanel shells", () => {
  it("lists a running shell when there are no sub-agents, instead of the empty state", () => {
    agentsMock.mockReturnValue([]);
    shellsMock.mockReturnValue([
      shell(),
      shell({ taskId: "bx0", command: "make build", finished: true, endedAt: new Date().toISOString() }),
    ]);
    const { container } = render(<BackgroundAgentsPanel sessionId="s-1" />);
    const text = container.textContent ?? "";
    expect(text).not.toContain("No background work yet");
    expect(text).toContain("Running · 1");
    expect(text).toContain("Recent · 1");
    expect(text.indexOf("npm run dev")).toBeLessThan(text.indexOf("make build"));
    expect(text).not.toContain("Shells");
  });

  it("groups shells and agents by Running and Recent, and filters them by kind", () => {
    agentsMock.mockReturnValue([
      agent(),
      agent({ agentId: "a2", toolCallId: "t2", description: "Old agent", status: "completed", endedAt: "2020-01-01" }),
    ]);
    shellsMock.mockReturnValue([
      shell(),
      shell({ taskId: "bx0", command: "make build", finished: true, endedAt: new Date().toISOString() }),
    ]);
    const { container, getByRole, rerender } = render(<BackgroundAgentsPanel sessionId="s-1" />);
    const text = () => container.textContent ?? "";
    expect(text()).toContain("Background · 4");
    const [running, recent] = [text().indexOf("Running · 2"), text().indexOf("Recent · 2")];
    expect(running).toBeGreaterThanOrEqual(0);
    for (const live of ["npm run dev", "Map backend lifecycle"]) expect(text().indexOf(live)).toBeLessThan(recent);
    for (const old of ["make build", "Old agent"]) expect(text().indexOf(old)).toBeGreaterThan(recent);
    fireEvent.click(getByRole("button", { name: "Shells 2" }));
    expect(text()).toContain("npm run dev");
    expect(text()).not.toContain("Map backend lifecycle");
    fireEvent.click(getByRole("button", { name: "Agents 2" }));
    expect(text()).not.toContain("npm run dev");
    expect(text()).toContain("Old agent");
    // With one kind left the chips go, and so does their filter.
    fireEvent.click(getByRole("button", { name: "Shells 2" }));
    agentsMock.mockReturnValue([]);
    rerender(<BackgroundAgentsPanel sessionId="s-1" />);
    shellsMock.mockReturnValue([]);
    agentsMock.mockReturnValue([agent()]);
    rerender(<BackgroundAgentsPanel sessionId="s-1" />);
    expect(text()).toContain("Map backend lifecycle");
  });

  it("shows the empty state with no agents and no shells", () => {
    agentsMock.mockReturnValue([]);
    const { container } = render(<BackgroundAgentsPanel sessionId="s-1" />);
    expect(container.textContent).toContain("No background work yet");
  });

  it("opens the command and its output", async () => {
    agentsMock.mockReturnValue([]);
    shellsMock.mockReturnValue([shell({ finished: true })]);
    taskOutputMock.mockResolvedValue({ exists: true, output: "listening on 3000", truncated: false });
    const { getByTitle } = render(<BackgroundAgentsPanel sessionId="s-1" />);
    fireEvent.click(getByTitle("Open command and output"));
    await waitFor(() => expect(document.body.textContent).toContain("listening on 3000"));
    expect(document.body.textContent).toContain("npm run dev");
    expect(taskOutputMock).toHaveBeenCalledWith("s-1", "bx1");
  });

  it("keeps an open shell dialog when the first background agent appears", async () => {
    agentsMock.mockReturnValue([]);
    shellsMock.mockReturnValue([shell({ finished: true })]);
    taskOutputMock.mockResolvedValue({ exists: true, output: "listening on 3000", truncated: false });
    const view = render(<BackgroundAgentsPanel sessionId="s-1" />);
    fireEvent.click(view.getByTitle("Open command and output"));
    await waitFor(() => expect(view.getByRole("dialog")).toBeTruthy());

    agentsMock.mockReturnValue([agent()]);
    view.rerender(<BackgroundAgentsPanel sessionId="s-1" />);
    expect(view.getByText("Background · 2")).toBeTruthy();
    expect(view.getByRole("dialog")).toBeTruthy();
  });

  it("says when the output is not available", async () => {
    agentsMock.mockReturnValue([]);
    shellsMock.mockReturnValue([shell({ finished: true })]);
    taskOutputMock.mockResolvedValue({ exists: false, output: "", truncated: false });
    const { getByTitle } = render(<BackgroundAgentsPanel sessionId="s-1" />);
    fireEvent.click(getByTitle("Open command and output"));
    await waitFor(() => expect(document.body.textContent).toContain("Output not available."));
  });
});

describe("BackgroundAgentsPanel shell dialog", () => {
  const openShell = async (over: Partial<BackgroundShell> = {}, out = {}) => {
    agentsMock.mockReturnValue([]);
    shellsMock.mockReturnValue([shell(over)]);
    taskOutputMock.mockResolvedValue({ exists: true, output: "line one", truncated: false, ...out });
    const view = render(<BackgroundAgentsPanel sessionId="s-1" />);
    const launcher = view.getByTitle("Open command and output");
    launcher.focus();
    fireEvent.click(launcher);
    await waitFor(() => expect(document.body.textContent).toContain("line one"));
    return { ...view, launcher };
  };

  it("closes on Escape and on a backdrop click, returning focus to the launcher", async () => {
    const { launcher } = await openShell({ finished: true });
    const dialog = document.querySelector('[role="dialog"]') as HTMLElement;
    expect(document.activeElement).toBe(dialog.firstElementChild);
    fireEvent.keyDown(window, { key: "Escape" });
    expect(document.querySelector('[role="dialog"]')).toBeNull();
    expect(document.activeElement).toBe(launcher);

    fireEvent.click(launcher);
    fireEvent.click(document.querySelector('[role="dialog"]') as HTMLElement);
    expect(document.querySelector('[role="dialog"]')).toBeNull();
  });

  it("keeps Tab inside the dialog", async () => {
    await openShell({ finished: true });
    const stops = [
      ...(document.querySelector('[role="dialog"]') as HTMLElement).querySelectorAll<HTMLElement>(
        "button, pre[tabindex]",
      ),
    ];
    expect(stops.some((el) => el.getAttribute("aria-label") === "Shell output")).toBe(true);
    const buttons = stops;
    const last = buttons[buttons.length - 1]!;
    last.focus();
    fireEvent.keyDown(document.activeElement!, { key: "Tab" });
    expect(document.activeElement).toBe(buttons[0]);
    fireEvent.keyDown(document.activeElement!, { key: "Tab", shiftKey: true });
    expect(document.activeElement).toBe(last);
  });

  it("toggles wrapping, flags a truncated tail and says when the command is unknown", async () => {
    await openShell({ command: "", finished: true }, { truncated: true });
    expect(document.body.textContent).toContain("(command unavailable)");
    expect(document.body.textContent).toContain("Showing the end of a long output.");
    const pre = document.querySelector("pre[class*='max-h']") as HTMLElement;
    expect(pre.className).toContain("whitespace-pre-wrap");
    fireEvent.click(document.querySelector("button[aria-pressed]") as HTMLElement);
    expect(pre.className).not.toContain("whitespace-pre-wrap");
  });

  it("names the output region and leaves a reader who scrolled up where they are", async () => {
    vi.useFakeTimers();
    try {
      agentsMock.mockReturnValue([]);
      shellsMock.mockReturnValue([shell()]);
      taskOutputMock.mockReset();
      const reply = (output: string) => ({ exists: true, output, truncated: false });
      taskOutputMock
        .mockResolvedValueOnce(reply("one"))
        .mockResolvedValueOnce(reply("one\ntwo"))
        .mockResolvedValue(reply("one\ntwo\nthree"));
      const view = render(<BackgroundAgentsPanel sessionId="s-1" />);
      fireEvent.click(view.getByTitle("Open command and output"));
      await act(() => vi.advanceTimersByTimeAsync(0));
      const out = view.getByRole("region", { name: "Shell output" });
      expect(out.textContent).toBe("one");
      Object.defineProperty(out, "scrollHeight", { value: 1000, configurable: true });
      Object.defineProperty(out, "clientHeight", { value: 100, configurable: true });

      await act(() => vi.advanceTimersByTimeAsync(2001));
      expect(out.textContent).toContain("two");
      expect(out.scrollTop).toBe(1000);

      out.scrollTop = 0;
      fireEvent.scroll(out);
      await act(() => vi.advanceTimersByTimeAsync(2001));
      expect(out.textContent).toContain("three");
      expect(out.scrollTop).toBe(0);
    } finally {
      vi.useRealTimers();
    }
  });

  it("tells a failed read apart from a missing file and retries a finished shell until it lands", async () => {
    vi.useFakeTimers();
    try {
      agentsMock.mockReturnValue([]);
      shellsMock.mockReturnValue([shell({ finished: true })]);
      taskOutputMock.mockReset();
      taskOutputMock
        .mockResolvedValueOnce(null)
        .mockResolvedValue({ exists: true, output: "recovered", truncated: false });
      const view = render(<BackgroundAgentsPanel sessionId="s-1" />);
      fireEvent.click(view.getByTitle("Open command and output"));
      await act(() => vi.advanceTimersByTimeAsync(0));
      expect(document.body.textContent).toContain("Could not load output.");
      expect(document.body.textContent).not.toContain("Output not available.");

      await act(() => vi.advanceTimersByTimeAsync(2001));
      expect(view.getByRole("region", { name: "Shell output" }).textContent).toBe("recovered");
      expect(document.body.textContent).not.toContain("Could not load output.");

      const calls = taskOutputMock.mock.calls.length;
      await act(() => vi.advanceTimersByTimeAsync(10_000));
      expect(taskOutputMock).toHaveBeenCalledTimes(calls);
    } finally {
      vi.useRealTimers();
    }
  });

  it("stops retrying a finished shell whose output never loads", async () => {
    vi.useFakeTimers();
    try {
      agentsMock.mockReturnValue([]);
      shellsMock.mockReturnValue([shell({ finished: true })]);
      taskOutputMock.mockReset();
      taskOutputMock.mockResolvedValue(null);
      const view = render(<BackgroundAgentsPanel sessionId="s-1" />);
      fireEvent.click(view.getByTitle("Open command and output"));
      await act(() => vi.advanceTimersByTimeAsync(30_000));
      expect(taskOutputMock).toHaveBeenCalledTimes(6);
      expect(document.body.textContent).toContain("Could not load output.");
    } finally {
      vi.useRealTimers();
    }
  });

  it("polls a running shell one read at a time and stops once it finishes", async () => {
    vi.useFakeTimers();
    try {
      agentsMock.mockReturnValue([]);
      shellsMock.mockReturnValue([shell()]);
      let release: (v: unknown) => void = () => {};
      taskOutputMock.mockReset();
      taskOutputMock
        .mockImplementationOnce(() => new Promise((r) => (release = r)))
        .mockResolvedValue({ exists: true, output: "later", truncated: false });
      const view = render(<BackgroundAgentsPanel sessionId="s-1" />);
      fireEvent.click(view.getByTitle("Open command and output"));
      await vi.advanceTimersByTimeAsync(10_000);
      expect(taskOutputMock).toHaveBeenCalledTimes(1);

      release({ exists: true, output: "first", truncated: false });
      await vi.advanceTimersByTimeAsync(2000);
      expect(taskOutputMock).toHaveBeenCalledTimes(2);

      shellsMock.mockReturnValue([shell({ finished: true })]);
      view.rerender(<BackgroundAgentsPanel sessionId="s-1" />);
      await vi.advanceTimersByTimeAsync(0);
      const afterFinish = taskOutputMock.mock.calls.length;
      await vi.advanceTimersByTimeAsync(10_000);
      expect(taskOutputMock).toHaveBeenCalledTimes(afterFinish);
    } finally {
      vi.useRealTimers();
    }
  });
});

describe("BackgroundAgentsPanel", () => {
  it("groups a workflow's agents under the run and its phases", () => {
    const wf = (phase: string) => ({ run_id: "wf_1", name: "issue-drafts", phase });
    const ended = new Date().toISOString();
    agentsMock.mockReturnValue([
      agent({ agentId: "p1", description: "plain task", status: "completed", endedAt: ended }),
      agent({ agentId: "d1", description: "draft:one", workflow: wf("Draft"), status: "completed", endedAt: ended }),
      agent({ agentId: "d2", description: "draft:two", workflow: wf("Draft"), status: "completed", endedAt: ended }),
      agent({ agentId: "v1", description: "verify:one", workflow: wf("Verify") }),
    ]);
    const { container } = render(<BackgroundAgentsPanel sessionId="s-1" />);
    const text = container.textContent ?? "";
    expect(text).toContain("Background · 4");
    expect(text).toContain("issue-drafts");
    expect(text).toContain("2 of 3 done");
    expect(text).toContain("Draft · 2/2");
    expect(text).toContain("Verify · 0/1");
    // The active run sorts first; its phases keep start order; plain agents stay ungrouped.
    const order = ["issue-drafts", "draft:one", "draft:two", "verify:one", "plain task"].map((s) => text.indexOf(s));
    expect(order).toEqual([...order].sort((a, b) => a - b));
    // Collapsing the run hides its agents only.
    const runHeader = [...container.querySelectorAll("button")].find((b) => b.textContent?.includes("issue-drafts"));
    fireEvent.click(runHeader!);
    expect(container.textContent).not.toContain("draft:one");
    expect(container.textContent).toContain("plain task");
  });

  it("keeps a run live between phases, until its task ends", () => {
    const ended = new Date().toISOString();
    agentsMock.mockReturnValue([
      agent({
        workflow: { run_id: "wf_1", name: "issue-drafts", phase: "Draft" },
        status: "completed",
        endedAt: ended,
      }),
    ]);
    runsMock.mockReturnValue({ "task-1": { taskId: "wfx", name: "issue-drafts", summary: null } });
    const runDot = (container: HTMLElement) =>
      [...container.querySelectorAll("button")]
        .find((b) => b.textContent?.includes("issue-drafts"))!
        .querySelector("span")!.className;
    tasksMock.mockReturnValue(["wfx"]);
    const gap = render(<BackgroundAgentsPanel sessionId="s-1" />);
    expect(runDot(gap.container)).toContain("animate-pulse");
    gap.unmount();
    tasksMock.mockReturnValue([]);
    const finished = render(<BackgroundAgentsPanel sessionId="s-1" />);
    expect(runDot(finished.container)).not.toContain("animate-pulse");
    runsMock.mockReturnValue({});
  });

  it("keeps the current run live when covered history reuses its task id, while retaining the old run", () => {
    const current = applyEvent(emptyAcpState(), {
      session_id: "s-1",
      seq: 20,
      event: {
        BackgroundTaskStarted: {
          task_id: "reused-task",
          tool_call_id: "current-tool",
          description: "current workflow",
          workflow: { run_id: "current-run", name: "Current workflow", summary: "Waiting for its next phase" },
        },
      },
    });
    const snapshot = currentControlSnapshot(current, { ready: true }, 20);
    let replay = applyReducedState(emptyAcpState(), snapshot.state, [], snapshot.seq);
    replay = applyEvent(replay, {
      session_id: "s-1",
      seq: 5,
      event: {
        BackgroundTaskStarted: {
          task_id: "reused-task",
          tool_call_id: "historical-tool",
          description: "old workflow",
          workflow: { run_id: "historical-run", name: "Historical workflow", summary: null },
        },
      },
    });
    replay = applyEvent(replay, {
      session_id: "s-1",
      seq: 6,
      event: {
        BackgroundTaskFinished: { task_id: "reused-task", ended_at: "2026-05-21T00:01:00Z" },
      },
    });
    const endedAt = "2026-05-21T00:00:30Z";
    agentsMock.mockReturnValue([
      agent({
        agentId: "current-agent",
        toolCallId: "current-tool",
        workflow: { run_id: "current-run", name: "Current workflow", phase: "Draft" },
        status: "completed",
        endedAt,
      }),
      agent({
        agentId: "historical-agent",
        toolCallId: "historical-tool",
        description: "Retained historical work",
        workflow: { run_id: "historical-run", name: "Historical workflow", phase: "Draft" },
        status: "completed",
        endedAt,
      }),
    ]);
    tasksMock.mockReturnValue(replay.backgroundTasks);
    runsMock.mockReturnValue(replay.workflowRuns);
    const panel = render(<BackgroundAgentsPanel sessionId="s-1" />);
    const runHeader = (name: string) =>
      [...panel.container.querySelectorAll("button")].find((button) => button.textContent?.includes(name))!;
    expect(runHeader("Current workflow").querySelector("span")!.className).toContain("animate-pulse");
    expect(runHeader("Historical workflow").querySelector("span")!.className).not.toContain("animate-pulse");
    expect(panel.container.textContent).toContain("Retained historical work");
    panel.unmount();
    tasksMock.mockReturnValue([]);
    runsMock.mockReturnValue({});
  });

  it("offers Stop on a running agent only when the session is writable", () => {
    agentsMock.mockReturnValue([agent()]);
    const stopButtons = (c: HTMLElement) => [...c.querySelectorAll("button")].filter((b) => b.textContent === "Stop");
    const open = (c: HTMLElement) =>
      fireEvent.click([...c.querySelectorAll("button")].find((b) => b.textContent?.includes("Map backend lifecycle"))!);
    // Writable: Stop shows in the pane header and in the agent's detail view.
    const writable = render(<BackgroundAgentsPanel sessionId="s-1" />);
    expect(stopButtons(writable.container)).toHaveLength(1);
    open(writable.container);
    expect(stopButtons(writable.container)).toHaveLength(1);
    writable.unmount();
    // Read-only (server read-only, trashed or archived): neither shows it.
    const locked = render(<BackgroundAgentsPanel sessionId="s-1" readOnly />);
    expect(stopButtons(locked.container)).toHaveLength(0);
    open(locked.container);
    expect(locked.container.textContent).toContain("do the thing");
    expect(stopButtons(locked.container)).toHaveLength(0);
  });

  it("lists a running agent with description, tool count, and last activity", () => {
    agentsMock.mockReturnValue([agent()]);
    const { container } = render(<BackgroundAgentsPanel sessionId="s-1" />);
    expect(container.textContent).toContain("Background · 1");
    expect(container.textContent).toContain("Map backend lifecycle");
    expect(container.textContent).toContain("running");
    expect(container.textContent).toContain("3 tools");
    expect(container.textContent).toContain("scanning files");
    // Internal id never surfaces.
    expect(container.textContent).not.toContain("a1");
  });

  it("expands to reveal prompt, model, result, and tool calls; never leaks the agent id", () => {
    // A finished agent, so the first button is the row toggle (no Stop).
    agentsMock.mockReturnValue([
      agent({
        status: "completed",
        endedAt: new Date().toISOString(),
        result: "found 12 files",
        tools: [
          { name: "Bash", title: "ls -la", ok: true },
          { name: "Read", title: "src/main.rs", ok: false },
          { name: "Grep", title: "tmux", ok: undefined },
        ],
      }),
    ]);
    const { container, getByRole } = render(<BackgroundAgentsPanel sessionId="s-1" />);
    expect(container.textContent).toContain("done");
    fireEvent.click(getByRole("button", { name: /Map backend lifecycle/ }));
    fireEvent.click(getByRole("button", { name: "Activity" }));
    for (const text of [
      "do the thing",
      "claude-opus-4-8",
      "found 12 files",
      "3 calls",
      "ls -la",
      "src/main.rs",
      "Grep",
    ]) {
      expect(container.textContent).toContain(text);
    }
    expect(container.textContent).not.toContain("a1");
  });

  it("shows a row duration only while active or once ended", () => {
    const startedAt = new Date(Date.now() - 65_000).toISOString();
    const ended = new Date(Date.parse(startedAt) + 30_000).toISOString();
    for (const [over, shown] of [
      [{ status: "running" }, /1m \d+s/],
      [{ status: "completed", endedAt: ended }, /30s/],
      [{ status: "stopped" }, null],
    ] as const) {
      agentsMock.mockReturnValue([agent({ startedAt, lastText: null, ...over })]);
      const { container, unmount } = render(<BackgroundAgentsPanel sessionId="s-1" readOnly />);
      const row = [...container.querySelectorAll("button")].find((b) => b.textContent?.includes("Map backend"))!;
      if (shown) expect(row.textContent, over.status).toMatch(shown);
      else expect(row.textContent, over.status).not.toMatch(/\d+s/);
      unmount();
    }
  });

  it("orders running agents before finished ones", () => {
    agentsMock.mockReturnValue([
      agent({ agentId: "done", toolCallId: "t-done", description: "Done one", status: "completed" }),
      agent({ agentId: "run", toolCallId: "t-run", description: "Running one", status: "running" }),
    ]);
    const { container } = render(<BackgroundAgentsPanel sessionId="s-1" />);
    const runIdx = container.textContent!.indexOf("Running one");
    const doneIdx = container.textContent!.indexOf("Done one");
    expect(runIdx).toBeGreaterThanOrEqual(0);
    expect(runIdx).toBeLessThan(doneIdx);
  });

  it("disables both dialog buttons while the interrupt request is in flight", async () => {
    const { useAcpSession } = await vi.importActual<typeof AcpSessionHooks>("../../../hooks/useAcpSession");
    installAcpFakes();
    const runtime = renderHook(() => useAcpSession("s-1"), { wrapper: profileWrapper });
    await flushAsync();
    lastSocket().open();
    lastSocket().message(currentControlSnapshot(runtime.result.current.state, { ready: true }));
    await flushAsync();
    let finish: (res: Response) => void = () => {};
    const fetchMock = vi.fn(() => new Promise<Response>((resolve) => (finish = resolve)));
    vi.stubGlobal("fetch", fetchMock);
    agentsMock.mockReturnValue([agent({ status: "running" })]);
    const { getByRole, queryByRole } = render(<BackgroundAgentsPanel sessionId="s-1" />);
    fireEvent.click(getByRole("button", { name: /stop/i }));
    fireEvent.click(getByRole("button", { name: "Interrupt session" }));
    await waitFor(() => expect(fetchMock).toHaveBeenCalledTimes(1));
    expect((getByRole("button", { name: "Cancel" }) as HTMLButtonElement).disabled).toBe(true);
    expect((getByRole("button", { name: "Interrupt session" }) as HTMLButtonElement).disabled).toBe(true);
    finish({ ok: true } as Response);
    await waitFor(() => expect(queryByRole("alertdialog")).toBeNull());
    runtime.unmount();
    vi.unstubAllGlobals();
  });

  it("closes an open Stop confirmation when the panel switches to another session", () => {
    const fetchMock = vi.fn(() => Promise.resolve({ ok: true } as Response));
    vi.stubGlobal("fetch", fetchMock);
    agentsMock.mockReturnValue([agent({ status: "running" })]);
    const view = render(<BackgroundAgentsPanel sessionId="s-1" />);
    fireEvent.click(view.getByRole("button", { name: /stop/i }));
    expect(view.getByRole("alertdialog")).toBeTruthy();
    view.rerender(<BackgroundAgentsPanel sessionId="s-2" />);
    expect(view.queryByRole("alertdialog")).toBeNull();
    expect(fetchMock).not.toHaveBeenCalled();
    vi.unstubAllGlobals();
  });

  it("hides the Stop button for finished or stalled agents (cancel would be a no-op)", () => {
    for (const over of [{ status: "completed", endedAt: new Date().toISOString() }, { status: "stalled" }] as const) {
      agentsMock.mockReturnValue([agent(over)]);
      const { queryByRole, unmount } = render(<BackgroundAgentsPanel sessionId="s-1" />);
      expect(queryByRole("button", { name: /stop/i }), over.status).toBeNull();
      unmount();
    }
  });

  describe("per-agent Stop", () => {
    const record = (over: Partial<SubagentRecord> = {}): SubagentRecord => ({
      session_id: "child-1",
      parent_session_id: "s-1",
      parent_tool_call_id: "task-1",
      state: "running",
      cancel_capable: true,
      ...over,
    });

    it("asks before POSTing the child cancel route, and surfaces a failure", async () => {
      const { useAcpSession } = await vi.importActual<typeof AcpSessionHooks>("../../../hooks/useAcpSession");
      installAcpFakes();
      const runtime = renderHook(() => useAcpSession("s-1"), { wrapper: profileWrapper });
      await flushAsync();
      lastSocket().open();
      lastSocket().message(currentControlSnapshot(runtime.result.current.state, { ready: true }));
      await flushAsync();
      const fetchMock = vi.fn(() =>
        Promise.resolve({ ok: false, status: 409, text: () => Promise.resolve("subagent cannot be cancelled") }),
      );
      vi.stubGlobal("fetch", fetchMock);
      agentsMock.mockReturnValue([agent()]);
      subagentsMock.mockReturnValue([record()]);
      const { getByRole, getByTitle, findByText } = render(<BackgroundAgentsPanel sessionId="s-1" />);
      fireEvent.click(getByTitle("Stop this sub-agent"));
      expect(fetchMock).not.toHaveBeenCalled();
      fireEvent.click(getByRole("button", { name: "Stop sub-agent" }));
      expect(fetchMock).toHaveBeenCalledWith("/api/sessions/s-1/acp/subagents/child-1/cancel", { method: "POST" });
      expect(await findByText(/Could not stop subagent \(409\)/)).toBeTruthy();
      runtime.unmount();
      vi.unstubAllGlobals();
      subagentsMock.mockReturnValue([]);
    });

    it("lists and stops a child that has no legacy background-agent record", async () => {
      const { useAcpSession } = await vi.importActual<typeof AcpSessionHooks>("../../../hooks/useAcpSession");
      installAcpFakes();
      const runtime = renderHook(() => useAcpSession("s-1"), { wrapper: profileWrapper });
      await flushAsync();
      lastSocket().open();
      lastSocket().message(currentControlSnapshot(runtime.result.current.state, { ready: true }));
      await flushAsync();
      const fetchMock = vi.fn(() => Promise.resolve({ ok: true, status: 200, text: () => Promise.resolve("") }));
      vi.stubGlobal("fetch", fetchMock);
      agentsMock.mockReturnValue([]);
      subagentsMock.mockReturnValue([
        record({ parent_tool_call_id: "msg-1", title: "Explore repo" }),
        record({
          session_id: "child-2",
          parent_tool_call_id: null,
          title: "Unlinked",
          state: "idle",
          stop_reason: "end_turn",
        }),
      ]);
      const { container, getAllByTitle, getByRole } = render(<BackgroundAgentsPanel sessionId="s-1" />);
      expect(container.textContent).toContain("Background · 2");
      expect(container.textContent).toContain("Explore repo");
      expect(container.textContent).toContain("Unlinked");
      expect(container.textContent).toContain("done");
      const stops = getAllByTitle("Stop this sub-agent");
      expect(stops).toHaveLength(1);
      fireEvent.click(stops[0]!);
      fireEvent.click(getByRole("button", { name: "Stop sub-agent" }));
      expect(fetchMock).toHaveBeenCalledWith("/api/sessions/s-1/acp/subagents/child-1/cancel", { method: "POST" });
      runtime.unmount();
      vi.unstubAllGlobals();
      subagentsMock.mockReturnValue([]);
    });

    it("opens a child with the prompt and calls its thread card shows", () => {
      const at = "2026-01-01T00:00:00Z";
      const launch: ActivityRow = {
        id: "r1",
        kind: "tool_start",
        text: "",
        at,
        tool: {
          id: "msg-1",
          name: "Explore repo",
          kind: "think",
          args_preview: JSON.stringify({ prompt: "find the flaky test" }),
          started_at: at,
        },
      };
      const call: ActivityRow = {
        id: "r2",
        kind: "tool_start",
        text: "",
        at,
        tool: {
          id: "c1",
          name: "cargo test",
          kind: "execute",
          args_preview: JSON.stringify({ command: "cargo test" }),
          started_at: at,
          parent_tool_call_id: "msg-1",
        },
      };
      agentsMock.mockReturnValue([]);
      subagentsMock.mockReturnValue([record({ parent_tool_call_id: "msg-1", title: "Explore repo" })]);
      activityMock.mockReturnValue([launch, call]);
      const { container, getByRole, unmount } = render(<BackgroundAgentsPanel sessionId="s-1" />);
      fireEvent.click(getByRole("button", { name: /Explore repo/ }));
      expect(container.textContent).toContain("find the flaky test");
      expect(container.textContent).toContain("1 call");
      expect(container.textContent).toContain("cargo test");
      expect(container.textContent).not.toContain("no prompt recorded");

      unmount();

      // A reload can page in the child's calls without its launch row.
      activityMock.mockReturnValue([call]);
      const paged = render(<BackgroundAgentsPanel sessionId="s-1" />);
      fireEvent.click(paged.getByRole("button", { name: /Explore repo/ }));
      expect(paged.container.textContent).toContain("1 call");
      expect(paged.container.textContent).toContain("cargo test");
      paged.unmount();

      // Before its card's row loads, the child shows its roster title and state only.
      activityMock.mockReturnValue([]);
      const bare = render(<BackgroundAgentsPanel sessionId="s-1" />);
      expect(bare.container.textContent).toContain("Explore repo");
      expect(bare.container.textContent).toContain("running");
      subagentsMock.mockReturnValue([]);
    });

    it("keeps a resumed child running past its first launch result and labels that output", () => {
      const at = "2026-01-01T00:00:00Z";
      const rows: ActivityRow[] = [
        {
          id: "r1",
          kind: "tool_start",
          text: "",
          at,
          tool: { id: "msg-1", name: "Explore repo", kind: "think", args_preview: "{}", started_at: at },
        },
        { id: "r2", kind: "tool_complete", toolCallId: "msg-1", text: "first report", at: "2026-01-01T00:01:00Z" },
      ];
      agentsMock.mockReturnValue([]);
      subagentsMock.mockReturnValue([
        record({ parent_tool_call_id: "msg-1", title: "Explore repo", background: true }),
      ]);
      activityMock.mockReturnValue(rows);
      const { container, getByRole, getByTitle } = render(<BackgroundAgentsPanel sessionId="s-1" />);
      expect(container.textContent).toContain("Running · 1");
      expect(container.textContent).not.toContain("Recent");
      expect(getByTitle("Stop this sub-agent")).toBeTruthy();
      fireEvent.click(getByRole("button", { name: /Explore repo/ }));
      expect(container.textContent).toContain("Output from an earlier run");
      expect(container.textContent).toContain("first report");
      subagentsMock.mockReturnValue([]);
      activityMock.mockReturnValue([]);
    });

    it("does not claim an idle resumed child wrote no report, with or without a first report", () => {
      for (const firstReport of ["first report", ""]) {
        const at = "2026-01-01T00:00:00Z";
        const rows: ActivityRow[] = [
          {
            id: "r1",
            kind: "tool_start",
            text: "",
            at,
            tool: { id: "msg-1", name: "Explore repo", kind: "think", args_preview: "{}", started_at: at },
          },
          { id: "r2", kind: "tool_complete", toolCallId: "msg-1", text: firstReport, at: "2026-01-01T00:01:00Z" },
          {
            id: "r3",
            kind: "tool_start",
            text: "",
            at,
            tool: {
              id: "c1",
              name: "Read",
              kind: "read",
              args_preview: "{}",
              started_at: "2026-01-01T00:02:00Z",
              parent_tool_call_id: "msg-1",
            },
          },
        ];
        agentsMock.mockReturnValue([]);
        subagentsMock.mockReturnValue([
          record({
            parent_tool_call_id: "msg-1",
            title: "Explore repo",
            background: true,
            state: "idle",
            stop_reason: "end_turn",
          }),
        ]);
        activityMock.mockReturnValue(rows);
        const { container, getByRole, unmount } = render(<BackgroundAgentsPanel sessionId="s-1" />);
        fireEvent.click(getByRole("button", { name: /Explore repo/ }));
        expect(container.textContent).toContain("Final report not captured.");
        expect(container.textContent).not.toContain("Finished without writing a report");
        expect(container.textContent?.includes("Output from an earlier run")).toBe(firstReport !== "");
        unmount();
        subagentsMock.mockReturnValue([]);
        activityMock.mockReturnValue([]);
      }
    });

    it("opens the detail Stop confirmation on the header's wrapping row, not in its action group", () => {
      agentsMock.mockReturnValue([agent()]);
      subagentsMock.mockReturnValue([record()]);
      const { getByRole, getByTitle } = render(<BackgroundAgentsPanel sessionId="s-1" />);
      fireEvent.click(getByRole("button", { name: /Map backend lifecycle/ }));
      fireEvent.click(getByTitle("Stop this sub-agent"));
      const row = getByRole("alertdialog").parentElement!;
      expect(row.className).toContain("flex-wrap");
      expect(row.querySelector("[aria-expanded]")?.textContent).toContain("Map backend lifecycle");
      subagentsMock.mockReturnValue([]);
    });

    it("lists a linked child once when a legacy record also covers it", () => {
      agentsMock.mockReturnValue([agent()]);
      subagentsMock.mockReturnValue([record()]);
      const { container } = render(<BackgroundAgentsPanel sessionId="s-1" />);
      expect(container.textContent).toContain("Background · 1");
      subagentsMock.mockReturnValue([]);
    });

    it("is hidden without a cancel-capable record or for an inactive agent", () => {
      const cases: [BackgroundAgent, SubagentRecord[]][] = [
        [agent(), []],
        [agent(), [record({ cancel_capable: false })]],
        [agent({ status: "completed", endedAt: new Date().toISOString() }), [record()]],
      ];
      for (const [a, roster] of cases) {
        agentsMock.mockReturnValue([a]);
        subagentsMock.mockReturnValue(roster);
        const { queryByTitle, unmount } = render(<BackgroundAgentsPanel sessionId="s-1" />);
        expect(queryByTitle("Stop this sub-agent")).toBeNull();
        unmount();
      }
      subagentsMock.mockReturnValue([]);
    });

    it("labels requires_action and unknown, with a Stop on the active ones", () => {
      agentsMock.mockReturnValue([
        agent({ agentId: "w", toolCallId: "t-w", status: "requires_action" }),
        agent({ agentId: "u", toolCallId: "t-u", status: "unknown" }),
      ]);
      subagentsMock.mockReturnValue([record({ parent_tool_call_id: "t-w" })]);
      const { container, getAllByTitle } = render(<BackgroundAgentsPanel sessionId="s-1" />);
      expect(container.textContent).toContain("Waiting on you");
      expect(container.textContent).toContain("Unknown");
      expect(getAllByTitle("Stop this sub-agent")).toHaveLength(1);
      subagentsMock.mockReturnValue([]);
    });

    describe("accepted subagent snapshot cards", () => {
      afterEach(() => {
        agentsMock.mockReturnValue([]);
        subagentsMock.mockReturnValue([]);
        tasksMock.mockReturnValue([]);
        runsMock.mockReturnValue({});
      });

      it.each([
        ["idle", "end_turn", "completed", "done", null],
        ["idle", "end_turn", "completed", "done", "2026-01-01T00:00:05Z"],
        ["idle", "error", "error", "error", null],
        ["idle", "error", "error", "error", "2026-01-01T00:00:05Z"],
        ["requires_action", null, "requires_action", "Waiting on you", null],
        ["requires_action", null, "requires_action", "Waiting on you", "2026-01-01T00:00:05Z"],
      ] as const)(
        "restores %s/%s as %s (%s) without inventing clock evidence %s",
        (state, stopReason, status, label, endedAt) => {
          const startedAt = "2026-01-01T00:00:00Z";
          const linked = agent({ startedAt, endedAt, status: endedAt === null ? "running" : "completed" });
          const local = agent({ agentId: "local-card", toolCallId: "local-tool", description: "Local-only card" });
          const localChild = record({
            session_id: "local-child",
            parent_tool_call_id: null,
            title: "Local-only child",
            cancel_capable: false,
          });
          const held = {
            ...emptyAcpState(),
            lastSeq: 7,
            backgroundAgents: [linked, local],
            subagents: [record(), localChild],
          };
          const header = currentControlSnapshot(held, { ready: true }, 8);
          const wire = {
            ...header.state,
            subagents: [record({ state, stop_reason: stopReason })],
          };
          const restored = applyReducedState(held, wire, header.unchanged, header.seq);
          expect(restored.backgroundAgents.find((item) => item.agentId === linked.agentId)).toMatchObject({
            status,
            startedAt,
            endedAt,
          });
          expect(restored.backgroundAgents.find((item) => item.agentId === local.agentId)).toEqual(local);
          expect(restored.subagents).toContainEqual(localChild);
          agentsMock.mockReturnValue(restored.backgroundAgents);
          subagentsMock.mockReturnValue(restored.subagents);
          tasksMock.mockReturnValue([]);
          runsMock.mockReturnValue({});
          const view = render(<BackgroundAgentsPanel sessionId="s-1" />);
          expect(view.getByText(label)).toBeTruthy();
          expect(view.queryAllByTitle("Stop this sub-agent")).toHaveLength(state === "idle" ? 0 : 1);
          expect(view.getByText("Local-only card")).toBeTruthy();
          expect(view.getByText("Local-only child")).toBeTruthy();

          const older = applyReducedState(
            restored,
            {
              ...wire,
              subagents: [record({ state: "running", stop_reason: null })],
            },
            [],
            7,
          );
          expect(older.backgroundAgents).toEqual(restored.backgroundAgents);
          expect(older.subagents).toEqual(restored.subagents);
          agentsMock.mockReturnValue(older.backgroundAgents);
          subagentsMock.mockReturnValue(older.subagents);
          view.rerender(<BackgroundAgentsPanel sessionId="s-1" />);
          expect(view.getByText(label)).toBeTruthy();
          expect(view.queryAllByTitle("Stop this sub-agent")).toHaveLength(state === "idle" ? 0 : 1);
          view.unmount();
        },
      );
    });
  });

  it("opens the shared detail view with the full prompt and result, and steps between agents", () => {
    agentsMock.mockReturnValue([
      agent({
        agentId: "a1",
        toolCallId: "t1",
        status: "completed",
        startedAt: "2026-01-01T00:00:10Z",
        endedAt: "2026-01-01T00:00:15Z",
        prompt: "a very long prompt that the narrow panel would clamp",
        result: "the complete final result text",
        tools: [{ name: "Bash", title: "ls", ok: true }],
      }),
      agent({
        agentId: "a2",
        toolCallId: "t2",
        description: "Second one",
        status: "completed",
        startedAt: "2026-01-01T00:00:00Z",
        endedAt: "2026-01-01T00:00:05Z",
      }),
    ]);
    const { getByRole, container } = render(<BackgroundAgentsPanel sessionId="s-1" />);
    fireEvent.click(getByRole("button", { name: /Map backend lifecycle/ }));
    // The same Input, Activity and Output sections the inline card shows.
    const text = container.textContent!;
    for (const part of ["Input", "Activity", "Output", "a very long prompt", "the complete final result text"]) {
      expect(text).toContain(part);
    }
    expect(text).toContain("Subagent 1 of 2");
    fireEvent.click(getByRole("button", { name: "Next subagent" }));
    expect(container.textContent).toContain("Subagent 2 of 2");
    fireEvent.click(getByRole("button", { name: /All background work/ }));
    expect(container.textContent).toContain("Background · 2");
  });
});

describe("BackgroundAgentsPanel copy", () => {
  it("copies the full prompt and result of an expanded agent", () => {
    const prompt = "line one\nline two\nline three\nline four\nline five\nline six";
    agentsMock.mockReturnValue([
      agent({ status: "completed", endedAt: new Date().toISOString(), prompt, result: "done" }),
    ]);
    const { getByRole } = render(<BackgroundAgentsPanel sessionId="s-1" />);
    fireEvent.click(getByRole("button", { name: /Map backend lifecycle/ }));
    fireEvent.click(getByRole("button", { name: "Copy prompt" }));
    expect(writeClipboard).toHaveBeenLastCalledWith(prompt);
    fireEvent.click(getByRole("button", { name: "Copy report" }));
    expect(writeClipboard).toHaveBeenLastCalledWith("done");
  });
});

describe("BackgroundAgentsPanel generic workflow runs", () => {
  it("uses current progress instead of covered history and still applies new progress", () => {
    const snapshot = currentControlSnapshot(emptyAcpState(), { ready: true }, 10);
    const state = applyReducedState(
      emptyAcpState(),
      {
        ...snapshot.state,
        lifecycle_runs: [{ run_id: "r1", progress: { label: "Indexing", completed: 2, total: 4 } }],
      },
      snapshot.unchanged,
      snapshot.seq,
    );
    const replay = applyEvent(state, {
      session_id: "s-1",
      seq: 9,
      event: { WorkflowRunFinished: { run_id: "r1" } },
    });
    agentsMock.mockReturnValue([]);
    lifecycleMock.mockReturnValue(replay.lifecycleRuns);
    const { getByRole, rerender } = render(<BackgroundAgentsPanel sessionId="s-1" />);
    expect(getByRole("status").textContent).toBe("Indexing 2/4");

    const live = applyEvent(replay, {
      session_id: "s-1",
      seq: 11,
      event: { WorkflowRunProgress: { run_id: "r1", progress: { label: "Indexing", completed: 3, total: 4 } } },
    });
    lifecycleMock.mockReturnValue(live.lifecycleRuns);
    rerender(<BackgroundAgentsPanel sessionId="s-1" />);
    expect(getByRole("status").textContent).toBe("Indexing 3/4");
  });

  it.each<[string, LifecycleRun, string, string | null]>([
    ["label with counts", { runId: "r1", progress: { label: "Indexing", completed: 1, total: 4 } }, "Indexing", "1/4"],
    ["run id and no count without progress", { runId: "run-7", progress: null }, "run-7", null],
    ["count without a total", { runId: "r2", progress: { label: "Scan", completed: 2 } }, "Scan", "2"],
    ["run id for an empty label", { runId: "r3", progress: { label: "", completed: 0, total: 2 } }, "r3", "0/2"],
  ])("shows %s", (_name, run, title, count) => {
    agentsMock.mockReturnValue([]);
    lifecycleMock.mockReturnValue([run]);
    const { container } = render(<BackgroundAgentsPanel sessionId="s-1" />);
    const text = container.textContent ?? "";
    expect(text).not.toContain("No background work yet");
    expect(text).toContain("Running · 1");
    expect(text).toContain(title);
    expect(text).not.toMatch(/null|undefined/);
    if (count) expect(text).toContain(count);
    const bar = container.querySelector('[role="progressbar"]');
    expect(bar === null).toBe(!run.progress?.total);
  });

  it("fills the bar to the completed share", () => {
    lifecycleMock.mockReturnValue([{ runId: "r1", progress: { completed: 1, total: 4 } }]);
    const { container } = render(<BackgroundAgentsPanel sessionId="s-1" />);
    const bar = container.querySelector('[role="progressbar"]');
    expect(bar?.getAttribute("aria-valuenow")).toBe("25");
    expect((bar?.firstElementChild as HTMLElement).style.width).toBe("25%");
  });

  it("announces progress changes in a polite status region", () => {
    const run = (completed: number): LifecycleRun => ({
      runId: "r1",
      progress: { label: "Indexing", completed, total: 4 },
    });
    lifecycleMock.mockReturnValue([run(1)]);
    const { getByRole, rerender } = render(<BackgroundAgentsPanel sessionId="s-1" />);
    expect(getByRole("status").textContent).toBe("Indexing 1/4");
    lifecycleMock.mockReturnValue([run(2)]);
    rerender(<BackgroundAgentsPanel sessionId="s-1" />);
    expect(getByRole("status").textContent).toBe("Indexing 2/4");
    expect(getByRole("status").getAttribute("aria-live")).toBe("polite");
  });

  it("carries the full label in the row title", () => {
    const label = "Indexing a very long workflow label that the row truncates";
    lifecycleMock.mockReturnValue([{ runId: "r1", progress: { label, completed: 1, total: 4 } }]);
    const { getByTitle } = render(<BackgroundAgentsPanel sessionId="s-1" />);
    expect(getByTitle(label).textContent).toBe(label);
  });
});
