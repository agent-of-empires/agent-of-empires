// @vitest-environment jsdom
// A pane Session's approval has no control stream behind it: the row publishes it and
// the endpoint answers it through the agent's plugin, so the POST body is the pin.

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";

import { PaneApprovals } from "./PaneApprovals";
import type { PendingApprovalSummary } from "../../lib/types";

function makeApproval(over: Partial<PendingApprovalSummary> = {}): PendingApprovalSummary {
  return { nonce: "pane-abc", tool_name: "Allow edit?", target: "", destructive: false, choice: false, ...over };
}

const fetchMock = vi.fn();

beforeEach(() => {
  fetchMock.mockReset();
  vi.stubGlobal("fetch", fetchMock);
});

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
});

// A 204 carries no body, which is exactly what the endpoint answers on success.
function jsonResponse(status: number, body = "", headers: Record<string, string> = {}): Response {
  return new Response(status === 204 ? null : body, { status, headers });
}

describe("PaneApprovals", () => {
  it("posts the decision to the approval endpoint and drops the answered card", async () => {
    fetchMock.mockResolvedValue(jsonResponse(204));
    const onResolved = vi.fn();
    render(<PaneApprovals sessionId="sess 1" approvals={[makeApproval()]} onResolved={onResolved} />);

    fireEvent.click(screen.getByRole("button", { name: /Allow/ }));

    await waitFor(() => expect(onResolved).toHaveBeenCalledWith("pane-abc"));
    expect(fetchMock).toHaveBeenCalledTimes(1);
    const [url, init] = fetchMock.mock.calls[0];
    expect(url).toBe("/api/sessions/sess%201/acp/approvals/pane-abc");
    expect(init.method).toBe("POST");
    expect(JSON.parse(init.body)).toEqual({ decision: "Allow" });
    expect(screen.queryByTestId("pane-approval")).toBeNull();
  });

  it("sends Deny and leaves the other pending card alone", async () => {
    fetchMock.mockResolvedValue(jsonResponse(204));
    render(
      <PaneApprovals
        sessionId="s-1"
        approvals={[makeApproval(), makeApproval({ nonce: "pane-def", tool_name: "Run command?" })]}
      />,
    );

    fireEvent.click(screen.getAllByRole("button", { name: /Deny/ })[0]);

    await waitFor(() => expect(screen.getAllByTestId("pane-approval")).toHaveLength(1));
    expect(JSON.parse(fetchMock.mock.calls[0][1].body)).toEqual({ decision: "Deny" });
    expect(screen.getByText("Run command?")).toBeTruthy();
  });

  it("shows the refusal and keeps the card answerable", async () => {
    fetchMock.mockResolvedValue(jsonResponse(409, "that approval is no longer pending"));
    render(<PaneApprovals sessionId="s-1" approvals={[makeApproval()]} />);

    fireEvent.click(screen.getByRole("button", { name: /Allow/ }));

    expect((await screen.findByTestId("pane-approval-error")).textContent).toBe("that approval is no longer pending");
    expect(screen.getByTestId("pane-approval")).toBeTruthy();
    expect((screen.getByRole("button", { name: /Allow/ }) as HTMLButtonElement).disabled).toBe(false);
  });

  it("drops a card whose prompt the daemon no longer holds", async () => {
    fetchMock.mockResolvedValue(
      jsonResponse(404, '{"error":"not_found","message":"Session not found"}', {
        "AoE-Error-Code": "pending_target_gone",
      }),
    );
    const onResolved = vi.fn();
    render(<PaneApprovals sessionId="s-1" approvals={[makeApproval()]} onResolved={onResolved} />);

    fireEvent.click(screen.getByRole("button", { name: /Allow/ }));

    await waitFor(() => expect(onResolved).toHaveBeenCalledWith("pane-abc"));
    expect(screen.queryByTestId("pane-approval")).toBeNull();
    expect(screen.queryByTestId("pane-approval-error")).toBeNull();
  });

  it("shows the API's message rather than its JSON body", async () => {
    fetchMock.mockResolvedValue(jsonResponse(403, '{"error":"read_only","message":"Server is in read-only mode"}'));
    render(<PaneApprovals sessionId="s-1" approvals={[makeApproval()]} />);

    fireEvent.click(screen.getByRole("button", { name: /Allow/ }));

    expect((await screen.findByTestId("pane-approval-error")).textContent).toBe("Server is in read-only mode");
  });

  it("re-enables the card when the answer is not confirmed", async () => {
    fetchMock.mockRejectedValue(new DOMException("The operation timed out.", "TimeoutError"));
    render(<PaneApprovals sessionId="s-1" approvals={[makeApproval()]} />);

    fireEvent.click(screen.getByRole("button", { name: /Allow/ }));

    expect((await screen.findByTestId("pane-approval-error")).textContent).toContain("not confirmed");
    expect((screen.getByRole("button", { name: /Allow/ }) as HTMLButtonElement).disabled).toBe(false);
  });

  it("moves focus to the next card when the answered one leaves", async () => {
    fetchMock.mockResolvedValue(jsonResponse(204));
    render(
      <PaneApprovals
        sessionId="s-1"
        approvals={[makeApproval(), makeApproval({ nonce: "pane-def", tool_name: "Run command?" })]}
      />,
    );

    const allow = screen.getAllByRole("button", { name: /Allow/ })[0];
    allow.focus();
    fireEvent.click(allow);

    await waitFor(() => expect(screen.getAllByTestId("pane-approval")).toHaveLength(1));
    expect(document.activeElement).toBe(screen.getByRole("button", { name: /Allow/ }));
  });

  it("refuses to answer on a read-only server", () => {
    render(<PaneApprovals sessionId="s-1" approvals={[makeApproval()]} readOnly />);

    expect((screen.getByRole("button", { name: /Allow/ }) as HTMLButtonElement).disabled).toBe(true);
    expect((screen.getByRole("button", { name: /Deny/ }) as HTMLButtonElement).disabled).toBe(true);
    expect(screen.getByText("The server is read-only.")).toBeTruthy();
    expect(fetchMock).not.toHaveBeenCalled();
  });

  it("renders nothing without a published approval", () => {
    const { container } = render(<PaneApprovals sessionId="s-1" approvals={[]} />);
    expect(container.firstChild).toBeNull();
  });
});
