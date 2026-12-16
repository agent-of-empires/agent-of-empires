// @vitest-environment jsdom

import { afterEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";

import type { AccessRequest } from "../../../lib/types";
import { answerAccessRequest } from "../../../lib/api";
import { AccessRequestCard } from "../AccessRequestCard";

vi.mock("../../../lib/api", () => ({ answerAccessRequest: vi.fn() }));

const answer = vi.mocked(answerAccessRequest);

const escalate: AccessRequest = {
  id: 7,
  kind: "escalate",
  level: "profile",
  reason: "Needs to list every session",
  created_at: "2026-12-08T10:00:00Z",
};
const adopt: AccessRequest = {
  id: 9,
  kind: "adopt",
  child: "fedcba9876543210",
  reason: "Started it by hand",
  created_at: "2026-12-08T10:00:00Z",
};

afterEach(() => {
  cleanup();
  answer.mockReset();
});

describe("AccessRequestCard", () => {
  it("grants the asked level as it is", async () => {
    answer.mockResolvedValue({ ok: true, mutation: null });
    render(<AccessRequestCard sessionId="s1" request={escalate} />);
    expect(screen.getByText("Needs to list every session")).toBeTruthy();
    fireEvent.click(screen.getByTestId("access-request-allow"));
    await waitFor(() => expect(answer).toHaveBeenCalledWith("s1", { request_id: 7, accept: true }));
  });

  it("offers only levels up to the asked one and sends a lowered pick", async () => {
    answer.mockResolvedValue({ ok: true, mutation: null });
    render(<AccessRequestCard sessionId="s1" request={escalate} />);
    const select = screen.getByTestId("access-request-level") as HTMLSelectElement;
    expect([...select.options].map((o) => o.value)).toEqual(["tree", "profile"]);
    fireEvent.change(select, { target: { value: "tree" } });
    fireEvent.click(screen.getByTestId("access-request-allow"));
    await waitFor(() => expect(answer).toHaveBeenCalledWith("s1", { request_id: 7, accept: true, level: "tree" }));
  });

  it("denies without a level and shows an error when the answer fails", async () => {
    answer.mockResolvedValue({ ok: false });
    render(<AccessRequestCard sessionId="s1" request={escalate} />);
    fireEvent.click(screen.getByTestId("access-request-deny"));
    await waitFor(() => expect(answer).toHaveBeenCalledWith("s1", { request_id: 7, accept: false }));
    await waitFor(() => expect(screen.getByTestId("access-request-error")).toBeTruthy());
    expect((screen.getByTestId("access-request-deny") as HTMLButtonElement).disabled).toBe(false);
  });

  it("tells a replaced request apart from a failed answer", async () => {
    answer.mockResolvedValue({
      ok: false,
      code: "request_changed",
      message: "The session replaced its request. Review the new one before answering.",
    });
    render(<AccessRequestCard sessionId="s1" request={escalate} />);
    fireEvent.click(screen.getByTestId("access-request-allow"));
    await waitFor(() =>
      expect(screen.getByTestId("access-request-error").textContent).toBe(
        "The session replaced its request. Review the new one before answering.",
      ),
    );
  });

  it("names the session an adopt takes and offers Adopt", () => {
    render(<AccessRequestCard sessionId="s1" request={adopt} peerTitle="hand started" />);
    expect(screen.getByTestId("access-request-card").textContent).toMatch(/approve their tool calls/);
    const child = screen.getByTestId("access-request-peer") as HTMLAnchorElement;
    expect(child.textContent).toBe("hand started");
    expect(child.getAttribute("href")).toBe("/session/fedcba9876543210");
    expect(screen.getByTestId("access-request-allow").textContent).toBe("Adopt");
    expect(screen.queryByTestId("access-request-level")).toBeNull();
  });
});
