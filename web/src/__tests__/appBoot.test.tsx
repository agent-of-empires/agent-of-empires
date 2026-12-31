// @vitest-environment jsdom

import { afterEach, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import { MemoryRouter } from "react-router-dom";
import App from "../App";
import { sessionResponse } from "../../tests/helpers/sessions";
import { ToastProvider } from "../components/Toasts";
import { getSettingsSchema, resetSettingsSchemaCache, type SessionSurfaces } from "../lib/api";
import { noteDaemonChanged } from "../lib/connectionState";
import { addError } from "../lib/errorLog";
import { LOGIN_REQUIRED_EVENT, TOKEN_EXPIRED_EVENT, installFetchErrorToasts } from "../lib/fetchInterceptor";

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
  vi.useRealTimers();
  resetSettingsSchemaCache();
});

const ok = (body: unknown, headers: Record<string, string> = {}) =>
  new Response(JSON.stringify(body), { status: 200, headers: { "content-type": "application/json", ...headers } });

// A successful answer for every other request the app makes while booting.
function bootResponse(path: string): Response {
  switch (path) {
    case "/api/login/status":
      return ok({ required: false, authenticated: true, elevated: true, elevated_until_secs: null });
    case "/api/sessions":
      return ok(
        { sessions: [], workspace_ordering: [] },
        { "aoe-runtime-epoch": "boot-test", "aoe-runtime-revision": "1" },
      );
    case "/api/plugins":
      return ok({ plugins: [], load_errors: [] });
    case "/api/plugins/commands":
      return ok({ commands: [] });
    case "/api/plugins/ui-state":
      return ok({ entries: [], notifications: [] });
    case "/api/tips":
      return ok({ enabled: false, tips: [] });
    case "/api/app-state/web-ui-state":
      return ok({});
    case "/api/theme/current":
      return ok({
        name: "empire",
        source: "builtin",
        appearance: "dark",
        web: { cssVars: {} },
        terminal: { cssVars: {} },
        syntax: { shikiTheme: "github-dark" },
      });
    case "/api/about":
      return ok({ version: "0.0.0", auth_required: false, passphrase_enabled: false, auth_mode: "none" });
    default:
      return new Response(null, { status: 204 });
  }
}

const renderApp = () =>
  render(
    <ToastProvider>
      <MemoryRouter>
        <App />
      </MemoryRouter>
    </ToastProvider>,
  );

it("boot leaves the schema uncached, so a read after a plugin install sees the new fields", async () => {
  let pluginInstalled = false;
  const calls: string[] = [];
  let settingsBodyRead!: () => void;
  const settingsConsumed = new Promise<void>((resolve) => (settingsBodyRead = resolve));
  vi.stubGlobal(
    "fetch",
    vi.fn(async (input: RequestInfo | URL) => {
      const path = String(input).split("?")[0]!;
      calls.push(path);
      if (path.endsWith("/api/settings/schema")) {
        return ok(pluginInstalled ? [{ section: "plugin", field: "provider_token" }] : []);
      }
      if (path.endsWith("/api/settings")) {
        const res = ok({});
        const readBody = res.json.bind(res);
        res.json = async () => {
          const body = await readBody();
          settingsBodyRead();
          return body;
        };
        return res;
      }
      return bootResponse(path);
    }),
  );

  renderApp();
  // The app has consumed the settings response; the awaits that follow it in
  // boot settle within the flush below, so a boot-time schema read would
  // already be recorded.
  await act(async () => {
    await settingsConsumed;
  });
  await act(async () => {});
  expect(calls.filter((p) => p.endsWith("/api/settings/schema"))).toEqual([]);

  pluginInstalled = true;
  expect(await getSettingsSchema()).toEqual([{ section: "plugin", field: "provider_token" }]);
});

it("a Daemon change during the first /api/about read asks again, and the old answer is dropped", async () => {
  const held: ((res: Response) => void)[] = [];
  const answer = (requests: typeof held, profile: string) =>
    act(async () => requests.forEach((resolve) => resolve(ok({ profile, read_only: false }))));
  vi.stubGlobal(
    "fetch",
    vi.fn((input: RequestInfo | URL) => {
      const path = String(input).split("?")[0]!;
      if (path === "/api/about") return new Promise<Response>((resolve) => void held.push(resolve));
      if (path === "/api/profiles") return Promise.resolve(ok([{ name: "Alpha" }, { name: "Beta" }]));
      return Promise.resolve(bootResponse(path));
    }),
  );
  renderApp();
  await act(async () => {});
  const before = held.splice(0);
  await act(async () => noteDaemonChanged());
  await answer(before, "Alpha");
  expect(screen.queryAllByRole("button", { name: /^New session/i })).toHaveLength(0);
  await answer(held, "Beta");
  fireEvent.click((await screen.findAllByRole("button", { name: /^New session/i }))[0]!);
  expect(await screen.findByText("Server default (Beta)")).toBeTruthy();
});

it("a refused read from before App mounted asks for the login, and one from before the sign-in does not", async () => {
  const held: ((res: Response) => void)[] = [];
  const refuse = () =>
    act(async () => held.shift()!(new Response(JSON.stringify({ error: "login_required" }), { status: 401 })));
  vi.stubGlobal(
    "fetch",
    vi.fn((input: RequestInfo | URL) => {
      const path = String(input).split("?")[0]!;
      if (path === "/api/projects/early") return new Promise<Response>((resolve) => void held.push(resolve));
      return Promise.resolve(path === "/api/login" ? ok({}) : bootResponse(path));
    }),
  );
  vi.stubGlobal("__aoeFetchPatched", false);
  installFetchErrorToasts();
  void window.fetch("/api/projects/early");
  renderApp();
  await screen.findAllByRole("button", { name: /^New session/i });
  await refuse();
  const passphrase = await screen.findByPlaceholderText(/passphrase/i);

  void window.fetch("/api/projects/early");
  fireEvent.change(passphrase, { target: { value: "secret" } });
  fireEvent.submit(passphrase);
  await screen.findAllByRole("button", { name: /^New session/i });
  await refuse();
  expect(screen.queryByPlaceholderText(/passphrase/i)).toBeNull();
});

it("a new token opens the dashboard without the errors from before it", async () => {
  vi.stubGlobal("fetch", async (input: RequestInfo | URL) => bootResponse(String(input).split("?")[0]!));
  renderApp();
  await act(async () => addError("Server error 500 from /api/private"));
  expect(screen.getByTestId("error-line")).toBeTruthy();
  act(() => void window.dispatchEvent(new Event(TOKEN_EXPIRED_EVENT)));
  fireEvent.change(screen.getByRole("textbox"), { target: { value: "a".repeat(64) } });
  fireEvent.submit(screen.getByRole("textbox"));
  await screen.findAllByRole("button", { name: /^New session/i });
  expect(screen.queryByTestId(/^error-(line|count)$/)).toBeNull();
});

it("a sign-in, also a renewed one, brings the theme that was refused before it", async () => {
  let signedIn = false;
  let theme = "dracula";
  vi.stubGlobal("fetch", async (input: RequestInfo | URL) => {
    const path = String(input).split("?")[0]!;
    if (path === "/api/login") signedIn = true;
    if (path === "/api/login/status") return ok({ required: true, authenticated: signedIn });
    if (path !== "/api/theme/current") return bootResponse(path);
    if (!signedIn) return new Response(JSON.stringify({ error: "login_required" }), { status: 401 });
    return ok({ ...(await bootResponse(path).json()), name: theme });
  });
  const signIn = async () => {
    const passphrase = await screen.findByPlaceholderText(/passphrase/i);
    fireEvent.change(passphrase, { target: { value: "secret" } });
    fireEvent.submit(passphrase);
    await vi.waitFor(() => expect(document.documentElement.dataset.theme).toBe(theme));
  };
  renderApp();
  await signIn();

  signedIn = false;
  theme = "zinc";
  act(() => void window.dispatchEvent(new Event(LOGIN_REQUIRED_EVENT)));
  await signIn();
});

it("the sign-in page takes the theme that the phone app answers with, also after the login status", async () => {
  let theme = "dracula";
  let answer!: (res: Response) => void;
  const themed = async () => ok({ ...(await bootResponse("/api/theme/current").json()), name: theme });
  vi.stubGlobal("fetch", async (input: RequestInfo | URL) => {
    const path = String(input).split("?")[0]!;
    if (path === "/api/login/status") return ok({ required: true, authenticated: false });
    if (path === "/api/theme/current") return new Promise<Response>((resolve) => (answer = resolve));
    return bootResponse(path);
  });
  renderApp();
  await screen.findByPlaceholderText(/passphrase/i);
  await act(async () => answer(await themed()));
  expect(document.documentElement.dataset.theme).toBe(theme);

  theme = "catppuccin-latte";
  act(() => void document.dispatchEvent(new Event("visibilitychange")));
  await act(async () => answer(await themed()));
  expect(document.documentElement.dataset.theme).toBe(theme);
});

it("a late Allow in a tab that went back leaves the login that another tab started with", async () => {
  vi.useFakeTimers();
  const tick = (ms = 0) => act(() => vi.advanceTimersByTimeAsync(ms));
  const sent: unknown[] = [];
  let signedIn = false;
  let answer!: (res: Response) => void;
  vi.stubGlobal("fetch", (input: RequestInfo | URL, init?: RequestInit) => {
    const path = String(input).split("?")[0]!;
    if (path === "/api/login/status") return Promise.resolve(ok({ required: true, authenticated: signedIn }));
    if (path === "/api/login/device/claim") return Promise.resolve(ok({ number: 47 }));
    if (!/device\/collect|logout/.test(path)) return Promise.resolve(bootResponse(path));
    sent.push([path, JSON.parse(String(init?.body ?? "{}")).finish]);
    return new Promise<Response>((resolve) => (answer = resolve));
  });
  const first = within(renderApp().container);
  await tick();
  fireEvent.click(first.getByRole("button", { name: /code/i }));
  fireEvent.change(first.getByRole("textbox"), { target: { value: "BCDF-GHJK" } });
  fireEvent.click(first.getByRole("button", { name: "Continue" }));
  await tick();
  await tick(1500);
  fireEvent.click(first.getByRole("button", { name: "Back" }));

  signedIn = true;
  const second = within(renderApp().container);
  await tick();
  expect(second.getAllByRole("button", { name: /^New session/i })).not.toHaveLength(0);
  answer(ok({}));
  await tick(5000);
  first.getByRole("textbox");
  expect(sent).toEqual([["/api/login/device/collect", false]]);
});

// Session alpha has its Terminal dialog open and ready; beta's switch read is held when asked.
async function pendingSwitches() {
  let finishSwitch: ((res: Response) => void) | undefined;
  let finishRead: ((res: Response) => void) | undefined;
  let holdRead = false;
  const paneOnly = {
    runtime: "pane",
    terminal: { keys: true, live_send: "single", attachment: "many" },
    structured: { transcript: "none", prompt: "none", plan: "none", approvals: "none", keys: false },
  } satisfies SessionSurfaces;
  const session = (id: string, view: "structured" | "terminal") =>
    sessionResponse({ id, title: id, view, acp_agent: "claude", acp_capable: true, project_path: `/tmp/${id}` });
  vi.stubGlobal(
    "fetch",
    vi.fn((input: RequestInfo | URL) => {
      const path = String(input).split("?")[0]!;
      if (path === "/api/sessions") {
        const body = {
          sessions: [session("alpha", "structured"), session("beta", "terminal")],
          workspace_ordering: [],
        };
        return Promise.resolve(ok(body, { "aoe-runtime-epoch": "boot-test", "aoe-runtime-revision": "1" }));
      }
      if (path.endsWith("/alpha/acp/terminal-check"))
        return Promise.resolve(ok({ context: "continues", reason: null, agent: "claude", container: null }));
      if (path.endsWith("/alpha/acp/disable")) return new Promise<Response>((resolve) => (finishSwitch = resolve));
      if (path.endsWith("/beta/surfaces")) {
        if (holdRead) return new Promise<Response>((resolve) => (finishRead = resolve));
        return Promise.resolve(ok(paneOnly));
      }
      return Promise.resolve(bootResponse(path));
    }),
  );
  renderApp();
  const openMenu = async (title: string) => {
    const row = (await screen.findAllByTestId("sidebar-session-row")).find((r) => r.textContent?.includes(title))!;
    fireEvent.contextMenu(row);
    return screen.findByTestId("sidebar-context-menu-switch-view");
  };

  fireEvent.click(await openMenu("alpha"));
  const confirm = screen.getByTestId<HTMLButtonElement>("switch-view-confirm");
  await vi.waitFor(() => expect(confirm.disabled).toBe(false));

  return {
    async confirmAlpha() {
      fireEvent.click(confirm);
      await vi.waitFor(() => expect(finishSwitch).toBeDefined());
    },
    async clickBeta() {
      const item = await openMenu("beta");
      holdRead = true;
      fireEvent.click(item);
      await vi.waitFor(() => expect(finishRead).toBeDefined());
    },
    async finishAlpha() {
      await act(async () => finishSwitch!(ok({})));
      await vi.waitFor(() => expect(screen.queryByTestId("switch-view-dialog")).toBeNull());
    },
    finishBetaRead: () => act(async () => finishRead!(ok(paneOnly))),
  };
}

it("a Terminal switch that finishes late leaves a pending switch click on another Session", async () => {
  const app = await pendingSwitches();
  await app.confirmAlpha();
  await app.clickBeta();
  await app.finishAlpha();
  await app.finishBetaRead();

  expect(screen.getByTestId("switch-view-dialog").textContent).toContain("beta");
});

it("confirming a Terminal switch drops an earlier switch click on another Session", async () => {
  const app = await pendingSwitches();
  await app.clickBeta();
  await app.confirmAlpha();
  await app.finishAlpha();
  await app.finishBetaRead();

  expect(screen.queryByTestId("switch-view-dialog")).toBeNull();
});
