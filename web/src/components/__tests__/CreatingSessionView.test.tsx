// @vitest-environment jsdom

import { afterEach, describe, expect, it, vi } from "vitest";
import { cleanup, render, screen } from "@testing-library/react";

import { CreatingSessionView } from "../CreatingSessionView";
import { forgetCreatingSession, noteCreatingSession } from "../../lib/creatingSessions";

const fetchCreateProgress = vi.fn();
vi.mock("../../lib/api", () => ({
  fetchCreateProgress: (...args: unknown[]) => fetchCreateProgress(...args),
}));

afterEach(() => {
  cleanup();
  forgetCreatingSession("s1");
  fetchCreateProgress.mockReset();
});

describe("CreatingSessionView", () => {
  it("shows the hook output of a create this tab sent, polled by its key", async () => {
    noteCreatingSession("s1", { key: "k1", waitingForUpdate: false });
    fetchCreateProgress.mockResolvedValue({ stage: "running_hooks", hook: "npm install", output: ["added 12"] });
    render(<CreatingSessionView sessionId="s1" />);
    expect((await screen.findByTestId("create-progress-hook")).textContent).toContain("npm install");
    expect(screen.getByTestId("create-progress-output").textContent).toContain("added 12");
    expect(fetchCreateProgress).toHaveBeenCalledWith("k1");
  });

  it("shows a plain starting state for a create sent elsewhere", () => {
    render(<CreatingSessionView sessionId="s1" />);
    expect(screen.getByTestId("create-progress").textContent).toContain("Setting up workspace");
    expect(fetchCreateProgress).not.toHaveBeenCalled();
  });
});
