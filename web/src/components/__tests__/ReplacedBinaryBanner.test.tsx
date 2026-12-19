// @vitest-environment jsdom

import { afterAll, afterEach, beforeAll, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { http, HttpResponse } from "msw";
import { setupServer } from "msw/node";

import type { ReplacedBinaryStatus } from "../../lib/api";
import { ReplacedBinaryBanner } from "../ReplacedBinaryBanner";
import { isQuickTunnelHost } from "../../lib/quickTunnel";

const server = setupServer();
beforeAll(() => server.listen({ onUnhandledRequest: "error" }));
afterAll(() => server.close());
afterEach(() => {
  cleanup();
  server.resetHandlers();
  vi.restoreAllMocks();
});

function status(overrides: Partial<ReplacedBinaryStatus> = {}): ReplacedBinaryStatus {
  return {
    report_id: 7,
    app_version: "1.23.0",
    build_version: "1.23.0-new",
    schema_version: 3,
    daemon_build_version: "1.22.1-old",
    daemon_schema_version: 3,
    can_restart: true,
    restarting: false,
    restart_failure: null,
    ...overrides,
  };
}

function mount(overrides: Partial<ReplacedBinaryStatus> = {}, restartable = true, daemonVersion = "1.22.1") {
  const onRestartAccepted = vi.fn();
  const onRefresh = vi.fn().mockResolvedValue(undefined);
  const view = render(
    <ReplacedBinaryBanner
      replaced={{ status: status(overrides), daemonVersion, restartable }}
      onRestartAccepted={onRestartAccepted}
      onRefresh={onRefresh}
    />,
  );
  return { ...view, onRestartAccepted, onRefresh };
}

function mockRestart(answer: () => Response | Promise<Response> = () => new HttpResponse(null, { status: 202 })) {
  const bodies: unknown[] = [];
  server.use(
    http.post("*/api/daemon/restart", async ({ request }) => {
      bodies.push(await request.json());
      return answer();
    }),
  );
  return bodies;
}

const refusal = (httpStatus: number, code?: string) =>
  new HttpResponse(null, { status: httpStatus, headers: code ? { "AoE-Error-Code": code } : {} });

const restartButton = () => screen.queryByRole("button", { name: /^restart$/i }) as HTMLButtonElement | null;
const press = (name: RegExp) => fireEvent.click(screen.getByRole("button", { name }));

describe("isQuickTunnelHost", () => {
  it.each([
    ["abc-def.trycloudflare.com", true],
    ["localhost", false],
    ["trycloudflare.com.example.org", false],
    ["xtrycloudflare.com", false],
  ])("%s is %s", (hostname, expected) => {
    expect(isQuickTunnelHost(hostname)).toBe(expected);
  });
});

describe("ReplacedBinaryBanner content", () => {
  it.each<[string, Partial<ReplacedBinaryStatus>, boolean, RegExp[], boolean]>([
    ["versions differ", {}, true, [/out of date/i, /1\.23\.0/, /1\.22\.1/, /sessions.*keep running/i], true],
    [
      "same versions",
      { app_version: "1.22.1", schema_version: 41, daemon_schema_version: 40 },
      true,
      [/\b41\b/, /\b40\b/],
      true,
    ],
    ["restarting", { restarting: true }, true, [/restarting/i], false],
    ["read-only or CityHall", {}, false, [/aoe serve --restart/], false],
    ["cannot restart", { can_restart: false }, true, [/aoe serve --restart/], false],
    ["restart failed", { restart_failure: "exit status: 3" }, true, [/exit status: 3/, /aoe logs/], true],
  ])("%s", (_name, overrides, restartable, texts, hasButton) => {
    const { container } = mount(overrides, restartable);
    for (const text of texts) expect(container.textContent).toMatch(text);
    expect(restartButton() !== null).toBe(hasButton);
    expect(screen.queryByRole("button", { name: /dismiss|close/i })).toBeNull();
  });
});

describe("ReplacedBinaryBanner restart", () => {
  it("sends the displayed report once, disables Restart while it runs, and reports the 202", async () => {
    let open!: () => void;
    const held = new Promise<void>((resolve) => (open = resolve));
    const bodies = mockRestart(async () => {
      await held;
      return new HttpResponse(null, { status: 202 });
    });
    const { onRestartAccepted } = mount();
    press(/^restart$/i);
    await waitFor(() => expect(bodies).toEqual([{ report_id: 7 }]));
    expect(restartButton()).toBeDisabled();
    expect(onRestartAccepted).not.toHaveBeenCalled();
    open();
    await waitFor(() => expect(onRestartAccepted).toHaveBeenCalledOnce());
    expect(bodies).toHaveLength(1);
  });

  it.each<[string, () => Response, boolean, RegExp | null]>([
    ["409 report_changed", () => refusal(409, "report_changed"), true, /(didn't|did not) start/i],
    [
      "409 daemon_restart_unavailable",
      () => refusal(409, "daemon_restart_unavailable"),
      true,
      /(didn't|did not) start/i,
    ],
    ["500", () => refusal(500, "daemon_restart_failed"), false, /(couldn't|could not) start/i],
    ["network error", () => HttpResponse.error(), true, null],
    ["502", () => refusal(502), true, null],
    ["503", () => refusal(503), true, null],
    ["504", () => refusal(504), true, null],
    ["403 elevation_required", () => refusal(403, "elevation_required"), false, null],
  ])("handles %s without a second request", async (_name, answer, refreshes, line) => {
    const bodies = mockRestart(answer);
    const { onRefresh, onRestartAccepted, container } = mount();
    press(/^restart$/i);
    await waitFor(() => expect(bodies).toHaveLength(1));
    expect(restartButton()).toBeDisabled();
    if (refreshes) await waitFor(() => expect(onRefresh).toHaveBeenCalledOnce());
    else await waitFor(() => expect(restartButton()).toBeEnabled());
    expect(onRefresh).toHaveBeenCalledTimes(refreshes ? 1 : 0);
    expect(onRestartAccepted).not.toHaveBeenCalled();
    if (line) await waitFor(() => expect(container.textContent).toMatch(line));
    else expect(container.textContent).not.toMatch(/(didn't|did not|couldn't|could not) start/i);
    expect(bodies).toHaveLength(1);
  });

  it("asks first on a quick tunnel, sends nothing on Cancel, and asks once per report across an elevation prompt", async () => {
    vi.spyOn(window, "location", "get").mockReturnValue({ ...window.location, hostname: "abc.trycloudflare.com" });
    const bodies = mockRestart(() => refusal(403, "elevation_required"));
    const { container } = mount();
    press(/^restart$/i);
    expect(container.textContent).toMatch(/new address/i);
    expect(container.textContent).toMatch(/aoe serve --status/);
    press(/cancel/i);
    expect(screen.queryByRole("button", { name: /cancel/i })).toBeNull();
    expect(bodies).toHaveLength(0);

    press(/^restart$/i);
    press(/confirm|restart anyway|yes/i);
    await waitFor(() => expect(bodies).toHaveLength(1));
    await waitFor(() => expect(restartButton()).toBeEnabled());
    press(/^restart$/i);
    await waitFor(() => expect(bodies).toHaveLength(2));
    expect(screen.queryByRole("button", { name: /cancel/i })).toBeNull();
  });
});
