// @vitest-environment jsdom

import { afterAll, afterEach, beforeAll, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { http, HttpResponse } from "msw";
import { setupServer } from "msw/node";

import type { ReplacedBinaryStatus, ServerAbout } from "../../lib/api";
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

function mount(
  overrides: Partial<ReplacedBinaryStatus> = {},
  restartable = true,
  { restartRequested = false, refreshed = null as ServerAbout | null } = {},
) {
  const onRestartAccepted = vi.fn();
  const onRefresh = vi.fn().mockResolvedValue(refreshed);
  const banner = (statusOverrides: Partial<ReplacedBinaryStatus>) => (
    <ReplacedBinaryBanner
      replaced={{ status: status(statusOverrides), daemonVersion: "1.22.1", restartable }}
      restartRequested={restartRequested}
      onRestartAccepted={onRestartAccepted}
      onRefresh={onRefresh}
    />
  );
  const view = render(banner(overrides));
  return {
    ...view,
    onRestartAccepted,
    onRefresh,
    rerenderWith: (next: Partial<ReplacedBinaryStatus>) => view.rerender(banner(next)),
  };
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
    ["versions differ", {}, true, [/out of date/i, /1\.23\.0/, /1\.22\.1/], true],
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
    const text = container.textContent ?? "";
    expect(/sessions keep running/i.test(text)).toBe(!text.includes("aoe serve --restart"));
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
    expect(restartButton()?.disabled).toBe(true);
    expect(onRestartAccepted).not.toHaveBeenCalled();
    open();
    await waitFor(() => expect(onRestartAccepted).toHaveBeenCalledOnce());
    expect(bodies).toHaveLength(1);
  });

  it.each<[string, () => Response, boolean, RegExp | null]>([
    ["409 report_changed", () => refusal(409, "report_changed"), true, /didn't start because the Daemon changed/],
    [
      "409 daemon_restart_unavailable",
      () => refusal(409, "daemon_restart_unavailable"),
      true,
      /The restart didn't start\. Check the banner/,
    ],
    ["403 access_policy_denied", () => refusal(403, "access_policy_denied"), false, /(couldn't|could not) start/i],
    ["network error", () => HttpResponse.error(), true, /may have begun/],
    ["502", () => refusal(502), true, /may have begun/],
    ["503", () => refusal(503), true, /may have begun/],
    ["504", () => refusal(504), true, /may have begun/],
    ["530 from a proxy", () => refusal(530), true, /may have begun/],
    ["403 elevation_required", () => refusal(403, "elevation_required"), false, null],
  ])("handles %s without a second request", async (_name, answer, refreshes, line) => {
    const bodies = mockRestart(answer);
    const { onRefresh, onRestartAccepted, container } = mount();
    press(/^restart$/i);
    await waitFor(() => expect(bodies).toHaveLength(1));
    if (refreshes) await waitFor(() => expect(onRefresh).toHaveBeenCalledOnce());
    else await waitFor(() => expect(restartButton()?.disabled).toBe(false));
    expect(onRefresh).toHaveBeenCalledTimes(refreshes ? 1 : 0);
    expect(onRestartAccepted).not.toHaveBeenCalled();
    if (line) await waitFor(() => expect(container.textContent).toMatch(line));
    else expect(container.textContent).not.toMatch(/(didn't|did not|couldn't|could not) start/i);
    expect(bodies).toHaveLength(1);
  });

  it.each([true, false])("after a 502, follows the re-read's restarting=%s", async (restarting) => {
    const refreshed = { replaced_binary: status({ restarting }) } as ServerAbout;
    mockRestart(() => refusal(502));
    const { onRestartAccepted, container } = mount({}, true, { refreshed });
    press(/^restart$/i);
    if (restarting) await waitFor(() => expect(onRestartAccepted).toHaveBeenCalledOnce());
    else await waitFor(() => expect(container.textContent).toMatch(/The restart didn't start\./));
    expect(onRestartAccepted).toHaveBeenCalledTimes(restarting ? 1 : 0);
  });

  it("gives up on a restart request with no answer and re-reads About", async () => {
    const deadline = new AbortController();
    vi.spyOn(AbortSignal, "timeout").mockReturnValue(deadline.signal);
    const bodies = mockRestart(() => new Promise<Response>(() => {}));
    const { onRefresh, container } = mount();
    press(/^restart$/i);
    await waitFor(() => expect(bodies).toHaveLength(1));
    deadline.abort();
    await waitFor(() => expect(restartButton()?.disabled).toBe(false));
    expect(onRefresh).toHaveBeenCalledOnce();
    expect(container.textContent).toMatch(/may have begun/);
  });

  it("keeps Restart disabled while a restart this page asked for runs", () => {
    mount({}, true, { restartRequested: true });
    expect(restartButton()?.disabled).toBe(true);
  });

  it("drops a refusal once the Daemon reports restarting, even after that restart fails", async () => {
    mockRestart(() => refusal(409, "daemon_restart_unavailable"));
    const { container, rerenderWith } = mount();
    press(/^restart$/i);
    await waitFor(() => expect(container.textContent).toMatch(/didn't start/));
    rerenderWith({ restarting: true });
    expect(container.textContent).not.toMatch(/didn't start/);
    rerenderWith({ restarting: false, restart_failure: "exec failed" });
    expect(container.textContent).not.toMatch(/didn't start/);
  });

  it("shows a report_changed line on the report its re-read brings, and drops it on a later one", async () => {
    mockRestart(() => refusal(409, "report_changed"));
    const refreshed = { replaced_binary: status({ report_id: 8 }) } as ServerAbout;
    const { container, rerenderWith } = mount({}, true, { refreshed });
    press(/^restart$/i);
    await waitFor(() => expect(restartButton()?.disabled).toBe(false));
    rerenderWith({ report_id: 8 });
    expect(container.textContent).toMatch(/didn't start because the Daemon changed/);
    rerenderWith({ report_id: 9 });
    expect(container.textContent).not.toMatch(/didn't start/);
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
    await waitFor(() => expect(restartButton()?.disabled).toBe(false));
    press(/^restart$/i);
    await waitFor(() => expect(bodies).toHaveLength(2));
    expect(screen.queryByRole("button", { name: /cancel/i })).toBeNull();
  });
});
