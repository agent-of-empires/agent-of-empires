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
const link: AccessRequest = {
  id: 8,
  kind: "link",
  peer: "0123456789abcdef",
  reason: "Shares the deploy",
  created_at: "2026-12-08T10:00:00Z",
};
const find: AccessRequest = {
  id: 10,
  kind: "find",
  keywords: ["staging", "restage"],
  reason: "Need the restage owner",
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

  it("goes away as soon as the answer is saved", async () => {
    answer.mockResolvedValue({ ok: true, mutation: null });
    render(<AccessRequestCard sessionId="s1" request={link} />);
    fireEvent.click(screen.getByTestId("access-request-deny"));
    await waitFor(() => expect(screen.queryByTestId("access-request-card")).toBeNull());
  });

  it("denies without a level and shows an error when the answer fails", async () => {
    answer.mockResolvedValue({ ok: false });
    render(<AccessRequestCard sessionId="s1" request={escalate} />);
    fireEvent.click(screen.getByTestId("access-request-deny"));
    await waitFor(() => expect(answer).toHaveBeenCalledWith("s1", { request_id: 7, accept: false }));
    await waitFor(() => expect(screen.getByTestId("access-request-error")).toBeTruthy());
    expect((screen.getByTestId("access-request-deny") as HTMLButtonElement).disabled).toBe(false);
  });

  it("applies the session the saved answer returns", async () => {
    const mutation = { session: { id: "s1" }, cursor: { epoch: "e", revision: 2n } } as never;
    answer.mockResolvedValue({ ok: true, mutation });
    const onSessionMutation = vi.fn();
    render(<AccessRequestCard sessionId="s1" request={escalate} onSessionMutation={onSessionMutation} />);
    fireEvent.click(screen.getByTestId("access-request-allow"));
    await waitFor(() => expect(onSessionMutation).toHaveBeenCalledWith(mutation));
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

  it("keeps the passphrase hint when elevation is what failed", async () => {
    answer.mockResolvedValue({ ok: false, code: "elevation_required", message: "Re-enter the passphrase to continue" });
    render(<AccessRequestCard sessionId="s1" request={escalate} />);
    fireEvent.click(screen.getByTestId("access-request-allow"));
    await waitFor(() => expect(screen.getByTestId("access-request-error").textContent).toMatch(/passphrase prompt/));
  });

  it("names the peer of a link with its title and a link to it", () => {
    render(<AccessRequestCard sessionId="s1" request={link} peerTitle="deploy helper" />);
    const peer = screen.getByTestId("access-request-peer") as HTMLAnchorElement;
    expect(peer.textContent).toBe("deploy helper");
    expect(peer.getAttribute("href")).toBe("/session/0123456789abcdef");
    expect(screen.queryByTestId("access-request-level")).toBeNull();
    expect(screen.getByTestId("access-request-card").textContent).toMatch(/send the other prompts/);
    expect(screen.queryByTestId("access-request-peer-level")).toBeNull();
  });

  it("shows the reach of the session a link or adopt names", () => {
    render(<AccessRequestCard sessionId="s1" request={link} peerTitle="deploy helper" peerLevel="full" />);
    expect(screen.getByTestId("access-request-peer-level").textContent).toBe("Its aoe tools reach: no limit.");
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

  it("shows the search keywords and offers Search", () => {
    render(<AccessRequestCard sessionId="s1" request={find} />);
    expect(screen.getByTestId("access-request-keywords").textContent).toBe("staging, restage");
    expect(screen.getByTestId("access-request-allow").textContent).toBe("Search");
    expect(screen.queryByTestId("access-request-level")).toBeNull();
  });
});
