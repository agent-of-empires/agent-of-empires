// @vitest-environment jsdom

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { RUNTIME_PROTOCOL_VERSION } from "../../lib/generated/runtimeProtocol";
import { clearProtocolReloadGuard, reloadOnProtocolMismatch } from "./protocolRefusal";

const runtime = (body: unknown, status = 200) => vi.fn(async () => new Response(JSON.stringify(body), { status }));

beforeEach(() => sessionStorage.clear());
afterEach(() => vi.unstubAllGlobals());

describe("reloadOnProtocolMismatch", () => {
  it("reloads once when the daemon speaks another protocol, and not again while the bundle stays stale", async () => {
    vi.stubGlobal("fetch", runtime({ protocol_version: RUNTIME_PROTOCOL_VERSION + 1 }));
    const reload = vi.fn();
    await reloadOnProtocolMismatch(reload);
    await reloadOnProtocolMismatch(reload);
    expect(reload).toHaveBeenCalledTimes(1);
  });

  it("reloads again after a successful open clears the guard", async () => {
    vi.stubGlobal("fetch", runtime({ protocol_version: RUNTIME_PROTOCOL_VERSION + 1 }));
    const reload = vi.fn();
    await reloadOnProtocolMismatch(reload);
    clearProtocolReloadGuard();
    await reloadOnProtocolMismatch(reload);
    expect(reload).toHaveBeenCalledTimes(2);
  });

  it.each([
    ["matching protocol", runtime({ protocol_version: RUNTIME_PROTOCOL_VERSION })],
    ["no protocol field", runtime({})],
    ["error status", runtime({ protocol_version: RUNTIME_PROTOCOL_VERSION + 1 }, 503)],
    ["unreachable daemon", vi.fn(async () => Promise.reject(new TypeError("offline")))],
  ])("does not reload on %s", async (_name, fetchMock) => {
    vi.stubGlobal("fetch", fetchMock);
    const reload = vi.fn();
    await reloadOnProtocolMismatch(reload);
    expect(reload).not.toHaveBeenCalled();
  });
});
