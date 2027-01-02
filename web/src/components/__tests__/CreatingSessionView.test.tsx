// @vitest-environment jsdom

import { afterEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen } from "@testing-library/react";

import { CreatingSessionView } from "../CreatingSessionView";

const fetchCreateProgress = vi.fn();
const fetchCreationOutcome = vi.fn();
vi.mock("../../lib/api", () => ({
  CREATE_OUTCOME_UNKNOWN: "create_outcome_unknown",
  fetchCreateProgress: (...args: unknown[]) => fetchCreateProgress(...args),
  fetchCreationOutcome: (...args: unknown[]) => fetchCreationOutcome(...args),
}));

afterEach(() => {
  cleanup();
  fetchCreateProgress.mockReset();
  fetchCreationOutcome.mockReset();
});

describe("CreatingSessionView", () => {
  it("polls the row's key for a create sent elsewhere", async () => {
    fetchCreateProgress.mockResolvedValue({ stage: "running_hooks", hook: "make", output: [] });
    render(<CreatingSessionView sessionId="s1" idempotencyKey="k2" />);
    expect((await screen.findByTestId("create-progress-hook")).textContent).toContain("make");
    expect(fetchCreateProgress).toHaveBeenCalledWith("k2");
  });

  it("names the sandbox image build while it runs", async () => {
    fetchCreateProgress.mockResolvedValue({ stage: "building_image", hook: null, output: [] });
    render(<CreatingSessionView sessionId="s1" idempotencyKey="k4" />);
    expect(await screen.findByText("Building the sandbox image...")).toBeTruthy();
  });

  it("says the outcome is unknown and offers Delete once the Daemon has no create behind the row", async () => {
    fetchCreateProgress.mockResolvedValue("create_outcome_unknown");
    const onDelete = vi.fn();
    render(<CreatingSessionView sessionId="s1" idempotencyKey="k3" onDelete={onDelete} />);
    expect((await screen.findByTestId("creating-session-unknown")).textContent).toContain("unknown");
    expect(screen.queryByTestId("create-progress")).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "Delete" }));
    expect(onDelete).toHaveBeenCalledWith(["s1"]);
  });
});
