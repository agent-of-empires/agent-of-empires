// @vitest-environment jsdom
//
// Switch-account dialog: names come from the server, confirm hands the pick to the
// caller and closes at once.

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { SwitchAccountModal } from "./SwitchAccountModal";

vi.mock("../../lib/api", () => ({
  fetchAccountTargets: vi.fn(),
}));

import { fetchAccountTargets } from "../../lib/api";

const mockTargets = vi.mocked(fetchAccountTargets);
const onSwitch = vi.fn();

const authStatus = {
  kind: "account" as const,
  label: "Claude Max",
  account: { email: "someone@example.com", plan: "Max" },
};

function renderModal(props: Partial<React.ComponentProps<typeof SwitchAccountModal>> = {}) {
  const onClose = vi.fn();
  render(
    <SwitchAccountModal
      open
      sessionId="s1"
      currentTool="claude-a"
      authStatus={authStatus}
      onSwitch={onSwitch}
      onClose={onClose}
      {...props}
    />,
  );
  return onClose;
}

beforeEach(() => {
  vi.clearAllMocks();
  mockTargets.mockResolvedValue(["claude-b", "claude-c"]);
});
afterEach(cleanup);

describe("SwitchAccountModal", () => {
  it("hands the picked account to the caller and closes at once", async () => {
    const onClose = renderModal();
    fireEvent.click(await screen.findByLabelText("claude-c"));
    fireEvent.click(screen.getByTestId("switch-account-confirm"));
    expect(onSwitch).toHaveBeenCalledWith("claude-c");
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it("blocks confirming while an automatic failover is running", async () => {
    renderModal({ failoverTo: "claude-b" });
    await screen.findByLabelText("claude-b");
    expect(screen.getByTestId("switch-account-failover").textContent).toContain("claude-b");
    const confirm = screen.getByTestId("switch-account-confirm") as HTMLButtonElement;
    expect(confirm.disabled).toBe(true);
    fireEvent.click(confirm);
    expect(onSwitch).not.toHaveBeenCalled();
  });
});
