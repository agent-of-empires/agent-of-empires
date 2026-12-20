// @vitest-environment jsdom

import { act, renderHook } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";

const { switchAcpProvider, reportError } = vi.hoisted(() => ({
  switchAcpProvider: vi.fn(),
  reportError: vi.fn(),
}));
vi.mock("../../../lib/api", () => ({ switchAcpProvider }));
vi.mock("../../../lib/toastBus", () => ({ reportError }));

import { useProviderSwitch } from "../useProviderSwitch";
import type { SwitchProviderResponse } from "../../../lib/api";

const PROVIDERS = [{ id: "api", label: "API" }];

function setup(server: string | null) {
  return renderHook(({ server }) => useProviderSwitch("s-1", PROVIDERS, server), {
    initialProps: { server },
  });
}

beforeEach(() => {
  switchAcpProvider.mockReset();
  reportError.mockReset();
});

describe("useProviderSwitch", () => {
  it("reports a refused switch and keeps the server's value", async () => {
    switchAcpProvider.mockRejectedValue(new Error("the session is mid-turn"));
    const { result } = setup("api");

    await act(() => result.current.set!("vertex"));

    expect(reportError).toHaveBeenCalledWith("Provider switch failed: the session is mid-turn");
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
