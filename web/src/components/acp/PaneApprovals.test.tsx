// @vitest-environment jsdom
// A pane Session's approval has no control stream behind it: the row publishes it and
// the endpoint answers it through the agent's plugin, so the POST body is the pin.

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";

import { PaneApprovals } from "./PaneApprovals";
import type { PendingApprovalSummary } from "../../lib/types";

function makeApproval(over: Partial<PendingApprovalSummary> = {}): PendingApprovalSummary {
  return {
    nonce: "pane-abc",
    tool_name: "Allow edit?",
    target: "",
    destructive: false,
    choice: false,
    ...over,
  };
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
  it("posts the decision and keeps the accepted choice retryable until the provider acknowledges it", async () => {
    fetchMock.mockResolvedValue(jsonResponse(204));
    const { rerender } = render(<PaneApprovals sessionId="sess 1" approvals={[makeApproval()]} />);

    fireEvent.click(screen.getByRole("button", { name: /Allow/ }));

    await waitFor(() => expect(screen.getByRole("button", { name: /Retry Allow/ })).toBeTruthy());
    expect(fetchMock).toHaveBeenCalledTimes(1);
    const [url, init] = fetchMock.mock.calls[0];
    expect(url).toBe("/api/sessions/sess%201/acp/approvals/pane-abc");
    expect(init.method).toBe("POST");
    expect(JSON.parse(init.body)).toEqual({ decision: "Allow" });

    // The card leaves when the row stops publishing the nonce: the provider acknowledged it.
    rerender(<PaneApprovals sessionId="sess 1" approvals={[]} />);
    expect(screen.queryByTestId("pane-approval")).toBeNull();
  });

  it("moves focus from the answer button to Retry after the broker accepts it", async () => {
    fetchMock.mockResolvedValue(jsonResponse(204));
    render(<PaneApprovals sessionId="s-1" approvals={[makeApproval()]} />);

    const allow = screen.getByRole("button", { name: /Allow/ });
    allow.focus();
    fireEvent.click(allow);

    const retry = await screen.findByRole("button", { name: /Retry Allow/ });
    expect(document.activeElement).toBe(retry);
  });

  it("keeps focus elsewhere when the accepted card turns into Retry", async () => {
    let release!: () => void;
    fetchMock.mockReturnValue(
      new Promise<Response>((resolve) => {
        release = () => resolve(jsonResponse(204));
      }),
    );
    render(<PaneApprovals sessionId="s-1" approvals={[makeApproval()]} />);

    fireEvent.click(screen.getByRole("button", { name: /Allow/ }));
    const elsewhere = document.createElement("button");
    document.body.appendChild(elsewhere);
    elsewhere.focus();
    release();

    await screen.findByRole("button", { name: /Retry Allow/ });
    expect(document.activeElement).toBe(elsewhere);
    elsewhere.remove();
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

    await waitFor(() => expect(screen.getByRole("button", { name: /Retry Deny/ })).toBeTruthy());
    expect(JSON.parse(fetchMock.mock.calls[0][1].body)).toEqual({
      decision: "Deny",
    });
    expect(screen.getByText("Run command?")).toBeTruthy();
    expect(screen.getByRole("button", { name: /Allow/ })).toBeTruthy();
  });

  it("shows the refusal in a mounted live status and keeps the card answerable", async () => {
    fetchMock.mockResolvedValue(jsonResponse(409, "that approval is no longer pending"));
    render(<PaneApprovals sessionId="s-1" approvals={[makeApproval()]} />);

    const card = screen.getByTestId("pane-approval");
    const status = screen.getByTestId("pane-approval-error");
    expect(status.getAttribute("role")).toBe("status");
    expect(status.getAttribute("aria-live")).toBe("polite");
    expect(status.textContent).toBe("");

    fireEvent.click(screen.getByRole("button", { name: /Allow/ }));

    await waitFor(() => expect(status.textContent).toBe("that approval is no longer pending"));
    expect(screen.getByTestId("pane-approval")).toBe(card);
    expect(status.isConnected).toBe(true);
    expect((screen.getByRole("button", { name: /Allow/ }) as HTMLButtonElement).disabled).toBe(false);
  });

  it("keeps focus on a refused Deny while the reply is pending and after it is refused", async () => {
    let release!: () => void;
    fetchMock.mockReturnValue(
      new Promise<Response>((resolve) => {
        release = () => resolve(jsonResponse(409, "that approval is no longer pending"));
      }),
    );
    render(<PaneApprovals sessionId="s-1" approvals={[makeApproval()]} />);

    const deny = screen.getByRole("button", { name: /Deny/ });
    deny.focus();
    fireEvent.click(deny);

    expect(deny.getAttribute("aria-disabled")).toBe("true");
    expect(document.activeElement).toBe(deny);

    release();
    expect((await screen.findByTestId("pane-approval-error")).textContent).toBe("that approval is no longer pending");
    expect(deny.getAttribute("aria-disabled")).toBeNull();
    expect(document.activeElement).toBe(deny);
  });

  it("associates each prompt's controls with its title and target through Retry", async () => {
    fetchMock.mockResolvedValue(jsonResponse(204));
    render(
      <PaneApprovals
        sessionId="s-1"
        approvals={[
          makeApproval({ nonce: "pane-a", tool_name: "Allow edit?", target: "src/app.ts" }),
          makeApproval({ nonce: "pane-b", tool_name: "Run command?" }),
        ]}
      />,
    );
    const [cardA, cardB] = screen.getAllByTestId("pane-approval");
    const description = (control: HTMLElement) =>
      (control.getAttribute("aria-describedby") ?? "")
        .split(" ")
        .map((id) => document.getElementById(id)?.textContent ?? null);
    const allowA = within(cardA).getByRole("button", { name: /^Allow$/ });
    const denyA = within(cardA).getByRole("button", { name: /^Deny$/ });
    const allowB = within(cardB).getByRole("button", { name: /^Allow$/ });

    expect(description(allowA)).toEqual(["Allow edit?", "src/app.ts"]);
    expect(description(denyA)).toEqual(["Allow edit?", "src/app.ts"]);
    expect(description(allowB)).toEqual(["Run command?"]);

    fireEvent.click(allowA);

    const retryA = await within(cardA).findByRole("button", { name: /Retry Allow/ });
    expect(description(retryA)).toEqual(["Allow edit?", "src/app.ts"]);
  });

  it("drops a card whose prompt the daemon no longer holds", async () => {
    fetchMock.mockResolvedValue(
      jsonResponse(404, '{"error":"not_found","message":"Session not found"}', {
        "AoE-Error-Code": "pending_target_gone",
      }),
    );
    render(<PaneApprovals sessionId="s-1" approvals={[makeApproval()]} />);

    fireEvent.click(screen.getByRole("button", { name: /Allow/ }));

    await waitFor(() => expect(screen.queryByTestId("pane-approval")).toBeNull());
    expect(screen.queryByTestId("pane-approval-error")).toBeNull();
  });

  it("keeps the card when a 404 does not name a gone prompt", async () => {
    fetchMock.mockResolvedValue(jsonResponse(404, '{"error":"not_found","message":"Session not found"}'));
    render(<PaneApprovals sessionId="s-1" approvals={[makeApproval()]} />);

    fireEvent.click(screen.getByRole("button", { name: /Allow/ }));

    expect((await screen.findByTestId("pane-approval-error")).textContent).toBe("Session not found");
    expect(screen.getByTestId("pane-approval")).toBeTruthy();
  });

  it("shows the API's message rather than its JSON body", async () => {
    fetchMock.mockResolvedValue(jsonResponse(403, '{"error":"read_only","message":"Server is in read-only mode"}'));
    render(<PaneApprovals sessionId="s-1" approvals={[makeApproval()]} />);

    fireEvent.click(screen.getByRole("button", { name: /Allow/ }));

    expect((await screen.findByTestId("pane-approval-error")).textContent).toBe("Server is in read-only mode");
  });

  it("turns a wake failure into a retry for that choice and preserves it across refresh", async () => {
    fetchMock.mockResolvedValue(
      jsonResponse(
        503,
        '{"error":"approval_wake_failed","message":"the decision is recorded but the pane was not woken"}',
        { "AoE-Error-Code": "approval_wake_failed" },
      ),
    );
    const { rerender } = render(<PaneApprovals sessionId="s-1" approvals={[makeApproval()]} />);

    fireEvent.click(screen.getByRole("button", { name: /Allow/ }));

    expect((await screen.findByTestId("pane-approval-error")).textContent).toContain("not woken");
    expect(screen.getByRole("button", { name: /Retry Allow/ })).toBeTruthy();
    expect(screen.queryByRole("button", { name: /^Deny$/ })).toBeNull();
    expect(screen.queryByRole("button", { name: /^Allow$/ })).toBeNull();

    // The broker's next row names the accepted decision and its retry state.
    rerender(<PaneApprovals sessionId="s-1" approvals={[makeApproval({ accepted_decision: "Allow", retry: true })]} />);
    expect(screen.getByRole("button", { name: /Retry Allow/ })).toBeTruthy();
    expect(screen.queryByRole("button", { name: /^Deny$/ })).toBeNull();

    fetchMock.mockResolvedValueOnce(jsonResponse(204));
    fireEvent.click(screen.getByRole("button", { name: /Retry Allow/ }));

    await waitFor(() => expect(screen.getByRole("button", { name: /Retry Allow/ })).toBeTruthy());
    expect(JSON.parse(fetchMock.mock.calls[1][1].body)).toEqual({
      decision: "Allow",
    });
  });

  it("draws only a retry for a published accepted choice", () => {
    render(<PaneApprovals sessionId="s-1" approvals={[makeApproval({ accepted_decision: "Deny", retry: true })]} />);

    expect(screen.getByRole("button", { name: /Retry Deny/ })).toBeTruthy();
    expect(screen.queryByRole("button", { name: /^Allow$/ })).toBeNull();
    expect(screen.queryByRole("button", { name: /^Deny$/ })).toBeNull();
  });

  it("re-enables the card and keeps focus on Allow when the answer is not confirmed", async () => {
    fetchMock.mockRejectedValue(new DOMException("The operation timed out.", "TimeoutError"));
    render(<PaneApprovals sessionId="s-1" approvals={[makeApproval()]} />);

    const allow = screen.getByRole("button", { name: /Allow/ });
    allow.focus();
    fireEvent.click(allow);

    const status = await screen.findByTestId("pane-approval-error");
    expect(status.textContent).toContain("not confirmed");
    expect(status.getAttribute("role")).toBe("status");
    expect(status.getAttribute("aria-live")).toBe("polite");
    expect((screen.getByRole("button", { name: /Allow/ }) as HTMLButtonElement).disabled).toBe(false);
    expect(document.activeElement).toBe(allow);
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

  it("draws no card for a choice approval, whose options are answers", () => {
    render(
      <PaneApprovals
        sessionId="s-1"
        approvals={[
          makeApproval({
            nonce: "pane-choice",
            tool_name: "Which database?",
            choice: true,
          }),
          makeApproval(),
        ]}
      />,
    );

    expect(screen.getAllByTestId("pane-approval")).toHaveLength(1);
    expect(screen.queryByText("Which database?")).toBeNull();
    expect(screen.getByText("Allow edit?")).toBeTruthy();
  });
});
