// @vitest-environment jsdom

import { act, renderHook } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";

const { switchAcpProvider, fetchProviderSwitchOutcome, reportError } = vi.hoisted(() => ({
  switchAcpProvider: vi.fn(),
  fetchProviderSwitchOutcome: vi.fn(),
  reportError: vi.fn(),
}));
vi.mock("../../../lib/api", async (importActual) => {
  const actual = await importActual<typeof api>();
  return { ...actual, switchAcpProvider, fetchProviderSwitchOutcome };
});
vi.mock("../../../lib/toastBus", () => ({ reportError }));

import { useProviderSwitch } from "../useProviderSwitch";
import type * as api from "../../../lib/api";
import { SwitchResultUnknownError, type SwitchProviderResponse } from "../../../lib/api";
import type { ProviderSwitchOutcome } from "../../../lib/acpTypes";

const PROVIDERS = [{ id: "api", label: "API" }];
const pendingOutcome: ProviderSwitchOutcome = {
  version: 1,
  switch_id: "switch-1",
  session_id: "s-1",
  provider: "vertex",
  revision: 3,
  state: "pending",
  committed: true,
  context_reset: null,
  reason: "awaiting_prompt",
  validation: null,
  successor_switch_id: null,
};

function setup(server: string | null) {
  return renderHook(({ server }) => useProviderSwitch("s-1", PROVIDERS, server), {
    initialProps: { server },
  });
}

beforeEach(() => {
  switchAcpProvider.mockReset();
  fetchProviderSwitchOutcome.mockReset();
  reportError.mockReset();
});

describe("useProviderSwitch", () => {
  it("ends the mutation spinner while conversation access remains pending", async () => {
    switchAcpProvider.mockResolvedValue({ ...response("s-1", "vertex"), outcome: pendingOutcome });
    const { result } = setup("api");
    await act(() => result.current.set!("vertex"));
    expect(result.current).toMatchObject({ current: "vertex", pending: null });
    expect(fetchProviderSwitchOutcome).not.toHaveBeenCalled();
  });

  it("finishes an unconfirmed POST without replaying it or holding the spinner for observation", async () => {
    switchAcpProvider.mockRejectedValue(new SwitchResultUnknownError("connection lost"));
    const status = Promise.withResolvers<ProviderSwitchOutcome | null>();
    fetchProviderSwitchOutcome.mockReturnValue(status.promise);
    const { result } = setup("api");
    await act(() => result.current.set!("vertex"));
    expect(result.current.pending).toBeNull();
    const switchId = switchAcpProvider.mock.calls[0]![2];
    expect(fetchProviderSwitchOutcome).toHaveBeenCalledWith("s-1", switchId);
    await act(async () => status.resolve(pendingOutcome));
    expect(switchAcpProvider).toHaveBeenCalledTimes(1);
    expect(reportError).not.toHaveBeenCalled();
  });

  it("detaches on unmount without cancelling the switch and remounts its outstanding POST", async () => {
    const request = deferred();
    switchAcpProvider.mockReturnValue(request.promise);
    const first = setup("api");
    let completion!: Promise<void>;
    act(() => {
      completion = first.result.current.set!("vertex");
    });
    first.unmount();
    const second = setup("api");
    expect(second.result.current.pending).toBe("vertex");
    await act(async () => {
      request.resolve({ ...response("s-1", "vertex"), outcome: pendingOutcome });
      await completion;
    });
    expect(second.result.current.pending).toBeNull();
    expect(switchAcpProvider).toHaveBeenCalledTimes(1);
  });

  it("reports a refused switch and keeps the server's value", async () => {
    switchAcpProvider.mockRejectedValue(new Error("the session is mid-turn"));
    const { result } = setup("api");

    await act(() => result.current.set!("vertex"));

    expect(reportError).toHaveBeenCalledWith("the session is mid-turn");
    expect(result.current).toMatchObject({ current: "api", pending: null });
  });
});
const response = (session_id: string, provider: string): SwitchProviderResponse => ({
  session_id,
  provider,
  model_cleared: true,
  status: "running",
});
const deferred = () => {
  let resolve!: (result: SwitchProviderResponse) => void;
  const promise = new Promise<SwitchProviderResponse>((done) => {
    resolve = done;
  });
  return { promise, resolve };
};

describe("provider request ownership", () => {
  it("does not let another session's late reply replace the active session's confirmed pick", async () => {
    const old = deferred();
    switchAcpProvider.mockImplementation((id: string, provider: string) =>
      id === "s1" ? old.promise : Promise.resolve(response(id, provider)),
    );
    const { result, rerender } = renderHook(({ id }) => useProviderSwitch(id, PROVIDERS, "api"), {
      initialProps: { id: "s1" },
    });
    let request!: Promise<void>;
    act(() => {
      request = result.current.set!("bedrock");
    });
    rerender({ id: "s2" });
    await act(async () => {
      await result.current.set!("vertex");
    });
    try {
      expect(result.current.current).toBe("vertex");
    } finally {
      await act(async () => {
        old.resolve(response("s1", "bedrock"));
        await request;
      });
    }
    expect(result.current.current).toBe("vertex");
    expect(result.current.pending).toBeNull();
  });
});
