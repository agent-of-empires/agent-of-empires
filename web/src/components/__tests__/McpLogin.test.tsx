// @vitest-environment jsdom

import { afterAll, afterEach, beforeAll, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { http, HttpResponse } from "msw";
import { setupServer } from "msw/node";

import type { McpLoginSummary, McpServerView, McpServersResponse } from "../../lib/api";
import { McpServers } from "../McpServers";

const AUTH_URL = "https://auth.example.test/authorize?client_id=c1&state=SAMPLE-STATE";
const REDIRECT = "http://127.0.0.1:1/callback?code=SAMPLE-CODE-1234&state=SAMPLE-STATE";
const LOGIN_ID = "a".repeat(64);

const server = setupServer();
beforeAll(() => server.listen({ onUnhandledRequest: "error" }));
afterEach(() => {
  cleanup();
  server.resetHandlers();
  localStorage.clear();
  sessionStorage.clear();
  vi.restoreAllMocks();
});
afterAll(() => server.close());

const docs: McpServerView = {
  name: "docs",
  transport: "http",
  url: "https://docs.example.test/mcp",
  provenance: "global",
  loginId: LOGIN_ID,
};

function surface(effective: McpServerView[]): McpServersResponse {
  return { agent: "claude", effective, keptOnRemoval: [], disabled: [], conflicts: [], driftPaused: false };
}

function login(overrides: Partial<McpLoginSummary> = {}): McpLoginSummary {
  return {
    id: LOGIN_ID,
    server: "docs",
    provenance: "global",
    project: null,
    resource_origin: "https://docs.example.test",
    needs_login: false,
    expires_at: null,
    ...overrides,
  };
}

interface Calls {
  starts: unknown[];
  completes: unknown[];
  deletes: string[];
  cancels: string[];
}

function serve(effective: McpServerView[], logins: () => McpLoginSummary[] | Response = () => []): Calls {
  const calls: Calls = { starts: [], completes: [], deletes: [], cancels: [] };
  server.use(
    http.delete("*/api/mcp/auth/attempts/:id", ({ params }) => {
      calls.cancels.push(String(params.id));
      return new HttpResponse(null, { status: 204 });
    }),
    http.get("*/api/mcp/servers", () => {
      const stored = logins();
      const ids = new Set(stored instanceof Response ? [] : stored.map((entry) => entry.id));
      return HttpResponse.json(
        surface(
          effective.map((s) =>
            s.loginId && !s.loginAction ? { ...s, loginAction: ids.has(s.loginId) ? "log_in_again" : "log_in" } : s,
          ),
        ),
      );
    }),
    http.get("*/api/mcp/auth", () => {
      const answer = logins();
      return answer instanceof Response ? answer : HttpResponse.json({ logins: answer });
    }),
  );
  return calls;
}

function startAnswers(calls: Calls, ...answers: (() => Response)[]) {
  server.use(
    http.post("*/api/mcp/auth/start", async ({ request }) => {
      calls.starts.push(await request.json());
      const next = answers.length > 1 ? answers.shift()! : answers[0]!;
      return next();
    }),
  );
}

const started = () =>
  HttpResponse.json({ attempt_id: "attempt-1", authorization_url: AUTH_URL, redirect_mode: "paste" });

function completeAnswers(calls: Calls, ...answers: (() => Response | Promise<Response>)[]) {
  server.use(
    http.post("*/api/mcp/auth/complete", async ({ request }) => {
      calls.completes.push(await request.json());
      const next = answers.length > 1 ? answers.shift()! : answers[0]!;
      return next();
    }),
  );
}

const refusal =
  (status: number, code: string, extra: Record<string, unknown> = {}) =>
  () =>
    HttpResponse.json(
      { error: code, message: "RAW-DAEMON-TEXT", ...extra },
      { status, headers: { "AoE-Error-Code": code } },
    );

async function openLogin(name = "docs") {
  fireEvent.click(await screen.findByRole("button", { name: `log in ${name}` }));
  return screen.findByRole("dialog", { name: `Log in to ${name}` });
}

function paste(dialog: HTMLElement, value: string) {
  fireEvent.change(within(dialog).getByLabelText("Address the browser ended up on"), { target: { value } });
  fireEvent.click(within(dialog).getByRole("button", { name: "Complete login" }));
}

describe("MCP login in the MCP servers tab", () => {
  it("logs in by pasting the redirect address and refreshes the list", async () => {
    let logins: McpLoginSummary[] = [];
    const calls = serve([docs], () => logins);
    startAnswers(calls, started);
    completeAnswers(calls, () => {
      logins = [login()];
      return HttpResponse.json({ id: LOGIN_ID, server: "docs", provenance: "global", verified: true });
    });
    render(<McpServers />);

    const dialog = await openLogin();
    expect(await within(dialog).findByRole("link", { name: "Open login page" })).toHaveProperty("href", AUTH_URL);
    expect(calls.starts).toEqual([{ server: "docs", provenance: "global" }]);
    const field = within(dialog).getByLabelText("Address the browser ended up on");
    expect(field.getAttribute("type")).toBe("text");
    expect(field.getAttribute("autocomplete")).toBe("off");
    paste(dialog, `  ${REDIRECT}\n`);

    expect(await within(dialog).findByText("Logged in. Running sessions need a respawn.")).toBeTruthy();
    expect(calls.completes).toEqual([{ attempt_id: "attempt-1", redirect_url: REDIRECT }]);
    expect(within(dialog).queryByLabelText("Address the browser ended up on")).toBeNull();
    const row = (await screen.findAllByTestId("mcp-server-row"))[0]!;
    await waitFor(() => expect(within(row).getByText("Logged in")).toBeTruthy());
    expect(within(row).getByRole("button", { name: "log out docs" })).toBeTruthy();
  });

  it("withdraws an attempt that arrives after the dialog was cancelled while starting", async () => {
    const calls = serve([docs]);
    let answer: (() => void) | undefined;
    const answered = new Promise<void>((resolve) => (answer = resolve));
    let requested: (() => void) | undefined;
    const arrived = new Promise<void>((resolve) => (requested = resolve));
    server.use(
      http.post("*/api/mcp/auth/start", async ({ request }) => {
        calls.starts.push(await request.json());
        requested!();
        await answered;
        return started();
      }),
    );
    render(<McpServers />);
    const dialog = await openLogin();
    await arrived;
    expect(within(dialog).getByText(/Starting the login/)).toBeTruthy();
    fireEvent.click(within(dialog).getByRole("button", { name: "Cancel" }));
    await waitFor(() => expect(screen.queryByRole("dialog", { name: "Log in to docs" })).toBeNull());
    expect(calls.cancels).toEqual([]);
    answer!();
    await waitFor(() => expect(calls.cancels).toEqual(["attempt-1"]));
  });

  describe("when the daemon takes the browser back itself", () => {
    const startedDaemon = () =>
      HttpResponse.json({ attempt_id: "attempt-1", authorization_url: AUTH_URL, redirect_mode: "daemon" });

    function statusAnswers(...answers: (() => Response)[]) {
      const polls: string[] = [];
      server.use(
        http.get("*/api/mcp/auth/attempts/:id", ({ params }) => {
          polls.push(String(params.id));
          const next = answers.length > 1 ? answers.shift()! : answers[0]!;
          return next();
        }),
      );
      return polls;
    }

    it("waits for the browser and finishes without a paste", async () => {
      let logins: McpLoginSummary[] = [];
      const calls = serve([docs], () => logins);
      startAnswers(calls, startedDaemon);
      const polls = statusAnswers(
        () => HttpResponse.json({ status: "pending" }),
        () => {
          logins = [login()];
          return HttpResponse.json({ status: "logged_in", verified: true });
        },
      );
      render(<McpServers />);
      const dialog = await openLogin();
      expect(await within(dialog).findByRole("link", { name: "Open login page" })).toHaveProperty("href", AUTH_URL);
      expect(within(dialog).getByText(/Waiting for the browser/)).toBeTruthy();
      expect(within(dialog).queryByLabelText("Address the browser ended up on")).toBeNull();
      expect(
        await within(dialog).findByText("Logged in. Running sessions need a respawn.", undefined, { timeout: 5000 }),
      ).toBeTruthy();
      expect(polls.length).toBeGreaterThanOrEqual(2);
      expect(new Set(polls)).toEqual(new Set(["attempt-1"]));
      expect(calls.completes).toEqual([]);
      const row = (await screen.findAllByTestId("mcp-server-row"))[0]!;
      await waitFor(() => expect(within(row).getByText("Logged in")).toBeTruthy());
    });

    it("withdraws the attempt when the dialog is cancelled", async () => {
      const calls = serve([docs]);
      startAnswers(calls, startedDaemon);
      statusAnswers(() => HttpResponse.json({ status: "pending" }));
      render(<McpServers />);
      const dialog = await openLogin();
      await within(dialog).findByText(/Waiting for the browser/);
      fireEvent.click(within(dialog).getByRole("button", { name: "Cancel" }));
      await waitFor(() => expect(calls.cancels).toEqual(["attempt-1"]));
    });
  });

  it.each([
    ["a not-found answer after the attempt finished", refusal(404, "mcp_login_not_found")],
    ["a lost response", () => HttpResponse.error()],
  ])("stays a success after %s when the status says logged in", async (_name, answer) => {
    const calls = serve([docs]);
    startAnswers(calls, started);
    completeAnswers(calls, answer);
    server.use(
      http.get("*/api/mcp/auth/attempts/:id", () => HttpResponse.json({ status: "logged_in", verified: true })),
    );
    render(<McpServers />);
    const dialog = await openLogin();
    await within(dialog).findByRole("link", { name: "Open login page" });
    paste(dialog, REDIRECT);
    expect(await within(dialog).findByText("Logged in. Running sessions need a respawn.")).toBeTruthy();
    expect(calls.completes).toHaveLength(1);
    expect(within(dialog).queryByText(/Start again/)).toBeNull();
  });

  it("keeps Complete disabled and finishes when a lost response left the attempt pending and it then lands", async () => {
    const calls = serve([docs]);
    startAnswers(calls, started);
    completeAnswers(calls, () => HttpResponse.error());
    let reads = 0;
    server.use(
      http.get("*/api/mcp/auth/attempts/:id", () => {
        reads += 1;
        return HttpResponse.json(reads < 3 ? { status: "pending" } : { status: "logged_in", verified: true });
      }),
    );
    render(<McpServers />);
    const dialog = await openLogin();
    await within(dialog).findByRole("link", { name: "Open login page" });
    paste(dialog, REDIRECT);
    await waitFor(() => expect(reads).toBeGreaterThanOrEqual(1));
    expect(
      within(dialog)
        .getByRole("button", { name: /Complete login|Checking|Completing/ })
        .hasAttribute("disabled"),
    ).toBe(true);
    expect(
      await within(dialog).findByText("Logged in. Running sessions need a respawn.", undefined, { timeout: 5000 }),
    ).toBeTruthy();
    expect(calls.completes).toHaveLength(1);
  });

  it("picks the login of the current URL among same-named logins", async () => {
    serve([{ ...docs, loginId: "d".repeat(64) }], () => [
      login({ needs_login: true }),
      login({ id: "d".repeat(64), resource_origin: "https://other.example.test" }),
    ]);
    render(<McpServers />);
    const row = (await screen.findAllByTestId("mcp-server-row"))[0]!;
    expect(await within(row).findByText("Logged in")).toBeTruthy();
    expect(within(row).queryByTestId("mcp-login-required")).toBeNull();
    expect(within(row).getByRole("button", { name: "log out docs" })).toBeTruthy();
  });

  it("shows the login state without any login action in CityHall client mode", async () => {
    serve([docs, { ...docs, name: "wiki", loginId: "b".repeat(64) }], () => [
      login({ needs_login: true }),
      login({ server: "wiki", id: "b".repeat(64) }),
    ]);
    render(<McpServers readOnly />);
    expect(await screen.findByTestId("mcp-login-required")).toBeTruthy();
    expect(screen.getByText("Logged in")).toBeTruthy();
    expect(screen.queryByRole("button", { name: /log in/ })).toBeNull();
    expect(screen.queryByRole("button", { name: /log out/ })).toBeNull();
  });

  it("offers Log in only for aoe-owned http servers", async () => {
    serve([
      docs,
      {
        name: "events",
        transport: "sse",
        url: "https://events.example.test/sse",
        provenance: "profile:work",
      },
      { name: "native", transport: "http", url: "https://n.example.test/mcp", provenance: "agent-native:claude" },
      { name: "local", transport: "stdio", command: "mcp-local", provenance: "global" },
      {
        name: "keyed",
        transport: "http",
        url: "https://k.example.test/mcp",
        headerNames: ["authorization"],
        provenance: "global",
      },
      { name: "repo", transport: "http", url: "https://r.example.test/mcp", provenance: "project-local" },
    ]);
    render(<McpServers />);
    await screen.findAllByTestId("mcp-server-row");
    const offered = screen
      .getAllByRole("button", { name: /^log in / })
      .map((button) => button.getAttribute("aria-label"));
    expect(offered).toEqual(["log in docs"]);
  });

  it("asks for the passphrase when a write needs elevation and keeps the pasted address", async () => {
    const calls = serve([docs]);
    startAnswers(calls, () => HttpResponse.json({ error: "elevation_required" }, { status: 403 }), started);
    completeAnswers(
      calls,
      () => HttpResponse.json({ error: "elevation_required" }, { status: 403 }),
      () => HttpResponse.json({ id: LOGIN_ID, server: "docs", provenance: "global", verified: true }),
    );
    render(<McpServers />);
    const dialog = await openLogin();
    expect(await within(dialog).findByRole("alert")).toHaveProperty(
      "textContent",
      "Confirm your passphrase, then try again.",
    );
    fireEvent.click(within(dialog).getByRole("button", { name: "Try again" }));
    await within(dialog).findByRole("link", { name: "Open login page" });

    paste(dialog, REDIRECT);
    expect(await within(dialog).findByRole("alert")).toHaveProperty(
      "textContent",
      "Confirm your passphrase, then try again.",
    );
    expect(within(dialog).getByLabelText("Address the browser ended up on")).toHaveProperty("value", REDIRECT);
    fireEvent.click(within(dialog).getByRole("button", { name: "Complete login" }));
    expect(await within(dialog).findByText("Logged in. Running sessions need a respawn.")).toBeTruthy();
    expect(calls.completes).toHaveLength(2);
  });

  it("maps refusals to their error code and never shows the daemon's text", async () => {
    const calls = serve([docs]);
    startAnswers(calls, started);
    completeAnswers(calls, refusal(400, "mcp_login_invalid"), refusal(410, "mcp_login_expired"));
    render(<McpServers />);
    const dialog = await openLogin();
    await within(dialog).findByRole("link", { name: "Open login page" });

    paste(dialog, "http://127.0.0.1:1/callback?code=WRONG&state=WRONG");
    expect((await within(dialog).findByRole("alert")).textContent).toMatch(/not the address this login/);
    expect(within(dialog).getByLabelText("Address the browser ended up on")).toHaveProperty("value", "");
    paste(dialog, REDIRECT);
    await waitFor(() => expect(within(dialog).getByRole("alert").textContent).toMatch(/expired/));
    expect(document.body.textContent).not.toContain("RAW-DAEMON-TEXT");
    expect(within(dialog).getByRole("button", { name: "Start again" })).toBeTruthy();
  });

  it("keeps no secret after the dialog closes", async () => {
    const consoleCalls: unknown[][] = [];
    for (const method of ["log", "info", "warn", "error", "debug"] as const) {
      vi.spyOn(console, method).mockImplementation((...args: unknown[]) => void consoleCalls.push(args));
    }
    const calls = serve([docs]);
    startAnswers(calls, started);
    completeAnswers(calls, () =>
      HttpResponse.json({ id: LOGIN_ID, server: "docs", provenance: "global", verified: true }),
    );
    render(<McpServers />);

    let dialog = await openLogin();
    await within(dialog).findByRole("link", { name: "Open login page" });
    fireEvent.change(within(dialog).getByLabelText("Address the browser ended up on"), { target: { value: REDIRECT } });
    fireEvent.click(within(dialog).getByRole("button", { name: "Cancel" }));
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());

    dialog = await openLogin();
    await within(dialog).findByRole("link", { name: "Open login page" });
    expect(within(dialog).getByLabelText("Address the browser ended up on")).toHaveProperty("value", "");
    paste(dialog, REDIRECT);
    await within(dialog).findByText("Logged in. Running sessions need a respawn.");
    fireEvent.click(within(dialog).getByRole("button", { name: "Close" }));
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());

    const stored = [localStorage, sessionStorage].flatMap((storage) =>
      Array.from({ length: storage.length }, (_, i) => `${storage.key(i)}=${storage.getItem(storage.key(i)!)}`),
    );
    const leaked = [...stored, JSON.stringify(consoleCalls), document.body.innerHTML, window.location.href];
    for (const secret of ["SAMPLE-CODE-1234", "SAMPLE-STATE"]) {
      expect(leaked.filter((text) => text.includes(secret))).toEqual([]);
    }
  });

  it("logs out after a confirmation and refreshes the list", async () => {
    let logins = [login()];
    const calls = serve([docs], () => logins);
    server.use(
      http.delete("*/api/mcp/auth/:id", ({ params }) => {
        calls.deletes.push(String(params.id));
        logins = [];
        return HttpResponse.json({ revocation_failed: false });
      }),
    );
    const confirm = vi.spyOn(window, "confirm").mockReturnValueOnce(false).mockReturnValueOnce(true);
    render(<McpServers />);

    fireEvent.click(await screen.findByRole("button", { name: "log out docs" }));
    expect(calls.deletes).toEqual([]);
    fireEvent.click(screen.getByRole("button", { name: "log out docs" }));
    await waitFor(() => expect(screen.getByRole("button", { name: "log in docs" }).textContent).toBe("Log in"));
    expect(confirm).toHaveBeenCalledWith('Log out of MCP server "docs"?');
    expect(calls.deletes).toEqual([LOGIN_ID]);
    expect(screen.queryByText("Logged in")).toBeNull();
  });
});

describe("MCP login eligibility from the daemon's answer", () => {
  it("Check login asks the daemon to probe again and then offers Log in", async () => {
    const asked: (string | null)[] = [];
    server.use(
      http.get("*/api/mcp/servers", ({ request }) => {
        const params = new URL(request.url).searchParams;
        const refresh = params.get("refresh");
        asked.push(refresh && `${refresh}:${params.get("only")}`);
        const checked: McpServerView = refresh
          ? { ...docs, loginAction: "log_in", loginSupport: "required" }
          : { ...docs, loginAction: "check_login", loginSupport: "unknown", loginSupportReason: "timeout" };
        return HttpResponse.json(surface([checked]));
      }),
      http.get("*/api/mcp/auth", () => HttpResponse.json({ logins: [] })),
    );
    render(<McpServers />);
    fireEvent.click(await screen.findByRole("button", { name: "check login docs" }));
    expect(await screen.findByRole("button", { name: "log in docs" })).toBeTruthy();
    expect(asked).toEqual([null, `true:${LOGIN_ID}`]);
  });
});
