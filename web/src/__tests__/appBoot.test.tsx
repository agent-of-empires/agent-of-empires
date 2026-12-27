// @vitest-environment jsdom

import { afterEach, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import { MemoryRouter } from "react-router-dom";
import App from "../App";
import { ToastProvider } from "../components/Toasts";
import { getSettingsSchema, resetSettingsSchemaCache } from "../lib/api";
import { noteDaemonChanged } from "../lib/connectionState";
import { addError } from "../lib/errorLog";
import { TOKEN_EXPIRED_EVENT, installFetchErrorToasts } from "../lib/fetchInterceptor";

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

it("a late Allow in a tab that went back leaves the sign-in that another tab finished", async () => {
  vi.useFakeTimers();
  const tick = (ms = 0) => act(() => vi.advanceTimersByTimeAsync(ms));
  const paths: string[] = [];
  let answerFirstTab!: (res: Response) => void;
  vi.stubGlobal("fetch", (input: RequestInfo | URL) => {
    const path = String(input).split("?")[0]!;
    const asked = paths.includes(path);
    paths.push(path);
    if (path === "/api/login/status") return Promise.resolve(ok({ required: true, authenticated: false }));
    if (path === "/api/login/device/claim") return Promise.resolve(ok({ number: 47 }));
    if (path !== "/api/login/device/collect") return Promise.resolve(bootResponse(path));
    return asked ? Promise.resolve(ok({})) : new Promise<Response>((resolve) => (answerFirstTab = resolve));
  });
  const openTabAndUseCode = async () => {
    const tab = within(renderApp().container);
    await tick();
    fireEvent.click(tab.getByRole("button", { name: /code/i }));
    fireEvent.change(tab.getByRole("textbox"), { target: { value: "BCDF-GHJK" } });
    fireEvent.click(tab.getByRole("button", { name: "Continue" }));
    await tick();
    tab.getByText("47");
    await tick(1500);
    return tab;
  };

  const first = await openTabAndUseCode();
  fireEvent.click(first.getByRole("button", { name: "Back" }));
  const second = await openTabAndUseCode();
  expect(second.getAllByRole("button", { name: /^New session/i })).not.toHaveLength(0);

  answerFirstTab(ok({}));
  await tick();
  first.getByRole("textbox");
  expect(paths).not.toContain("/api/logout");
});
