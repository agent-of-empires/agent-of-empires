// @vitest-environment jsdom

import { afterAll, afterEach, beforeAll, beforeEach, describe, expect, it, vi, type MockInstance } from "vitest";
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { http, HttpResponse } from "msw";
import { setupServer } from "msw/node";

import { writeClipboard } from "../../lib/clipboard";
import { SandboxLoginDialog, SandboxLoginStatusRow } from "../SandboxLoginDialog";

vi.mock("../../lib/clipboard", () => ({ writeClipboard: vi.fn().mockResolvedValue(true) }));

const URL_ONE = "https://login.example.test/authorize?code=true&state=SAMPLE-ONE";
const URL_TWO = "https://login.example.test/authorize?code=true&state=SAMPLE-TWO";
const CODE = "SAMPLE-CODE-1234#SAMPLE-STATE";

const server = setupServer();
beforeAll(() => server.listen({ onUnhandledRequest: "error" }));
afterAll(() => server.close());

// Unmounting cancels a live login with a request that outlives the test. Settle it before the
// next test registers handlers, or it lands in that test's `cancels`.
const cancelsInFlight = new Set<Promise<unknown>>();
let fetchSpy: MockInstance<typeof fetch>;
beforeEach(() => {
  const realFetch = globalThis.fetch;
  fetchSpy = vi.spyOn(globalThis, "fetch").mockImplementation((input, init) => {
    const request = realFetch(input, init);
    if (init?.method === "DELETE") cancelsInFlight.add(request);
    return request;
  });
});
afterEach(async () => {
  cleanup();
  await Promise.allSettled([...cancelsInFlight]);
  cancelsInFlight.clear();
  fetchSpy.mockRestore();
  server.resetHandlers();
});

interface Calls {
  starts: unknown[];
  codes: { loginId: string; body: unknown }[];
  cancels: string[];
  /** The lease each cancel carried, in order. */
  leases: (string | null)[];
  /** The lease each start named, in order; `starts` leaves it out. */
  startLeases: unknown[];
  /** The lease of each leave by lease alone, which names no login. */
  leaves: (string | null)[];
}

/** A start's body without its lease, which is random: the lease goes to `startLeases`. */
function recordStart(calls: Calls, body: unknown) {
  const { lease, ...rest } = body as { lease?: unknown };
  calls.startLeases.push(lease);
  calls.starts.push(rest);
}

/** A promise the test settles by hand, to hold a request open. */
function gate() {
  let open!: () => void;
  const opened = new Promise<void>((resolve) => {
    open = resolve;
  });
  return { opened, open };
}

function mockApi(overrides: {
  start?: () => Response | Promise<Response>;
  code?: (loginId: string) => Response | Promise<Response>;
}): Calls {
  const calls: Calls = { starts: [], codes: [], cancels: [], leases: [], startLeases: [], leaves: [] };
  let n = 0;
  server.use(
    http.delete("*/api/sandbox/login", ({ request }) => {
      calls.leaves.push(new URL(request.url).searchParams.get("lease"));
      return new HttpResponse(null, { status: 204 });
    }),
    http.post("*/api/sandbox/login", async ({ request }) => {
      recordStart(calls, await request.json());
      if (overrides.start) return overrides.start();
      n += 1;
      return HttpResponse.json({ login_id: `login-${n}`, lease: `lease-${n}`, url: n === 1 ? URL_ONE : URL_TWO });
    }),
    http.post("*/api/sandbox/login/:loginId/code", async ({ request, params }) => {
      const loginId = String(params.loginId);
      calls.codes.push({ loginId, body: await request.json() });
      return overrides.code ? overrides.code(loginId) : HttpResponse.json({ ok: true });
    }),
    http.delete("*/api/sandbox/login/:loginId", ({ params, request }) => {
      calls.cancels.push(String(params.loginId));
      calls.leases.push(new URL(request.url).searchParams.get("lease"));
      return new HttpResponse(null, { status: 204 });
    }),
  );
  return calls;
}

const err = (status: number, error: string, message?: string) =>
  HttpResponse.json(message === undefined ? { error } : { error, message }, { status });

/** The server's answer to what a login's code exchange came to; returns the login ids it was asked about. */
function mockOutcome(outcome: string): string[] {
  const asked: string[] = [];
  server.use(
    http.get("*/api/sandbox/login/:loginId", ({ params }) => {
      asked.push(String(params.loginId));
      return HttpResponse.json({ outcome });
    }),
  );
  return asked;
}

/** The first code's answer gets lost; later ones get `then`. */
function lostFirstAnswer(then: () => Response) {
  let n = 0;
  return () => {
    n += 1;
    return n === 1 ? HttpResponse.error() : then();
  };
}

const NOT_FOUND_TEXT = "That login ended. Start again for a new link.";
const ELEVATION_SUBMIT_TEXT = "Confirm your passphrase, then press Submit again.";

function codeInput(): HTMLInputElement {
  return screen.getByLabelText("Sign-in code") as HTMLInputElement;
}

function submitCode(value = CODE) {
  fireEvent.change(codeInput(), { target: { value } });
  fireEvent.click(screen.getByRole("button", { name: "Submit" }));
}

async function ready() {
  await screen.findByRole("link", { name: /sign in/i });
}

beforeEach(() => {
  vi.mocked(writeClipboard).mockClear();
});

describe("SandboxLoginDialog", () => {
  it("starts a login and shows the link with safe attributes and a hardened code field", async () => {
    const calls = mockApi({});
    render(<SandboxLoginDialog onClose={() => {}} />);

    const link = (await screen.findByRole("link", { name: /sign in/i })) as HTMLAnchorElement;
    expect(link.getAttribute("href")).toBe(URL_ONE);
    expect(link.getAttribute("target")).toBe("_blank");
    expect(link.getAttribute("rel")).toBe("noopener noreferrer");
    expect(calls.starts).toEqual([{ force: false }]);

    const input = codeInput();
    expect(input.type).toBe("password");
    expect(input.getAttribute("autocomplete")).toBe("off");
    expect(input.getAttribute("spellcheck")).toBe("false");
    expect(input.getAttribute("name")).toBe("sandbox-login-code");
    expect(input.getAttribute("data-1p-ignore")).not.toBeNull();
    expect(input.getAttribute("data-lpignore")).toBe("true");

    fireEvent.click(screen.getByRole("button", { name: "Copy link" }));
    expect(writeClipboard).toHaveBeenCalledWith(URL_ONE);
  });

  it("starts the login of the profile it is given, next to its tool and command", async () => {
    const calls = mockApi({});
    render(<SandboxLoginDialog tool="personal" command="my claude" profile="work" onClose={() => {}} />);
    await ready();
    expect(calls.starts).toEqual([{ force: false, tool: "personal", command: "my claude", profile: "work" }]);
  });

  it("asks for the outcome of its own login when it checks a lost answer", async () => {
    mockApi({ code: lostFirstAnswer(() => err(404, "login_not_found")) });
    const asked = mockOutcome("succeeded");
    const onLoggedIn = vi.fn();
    render(<SandboxLoginDialog tool="claude" profile="work" onClose={() => {}} onLoggedIn={onLoggedIn} />);
    await ready();

    submitCode();
    expect(await screen.findByRole("alert")).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "Submit" }));
    await waitFor(() => expect(onLoggedIn).toHaveBeenCalledTimes(1));
    expect(asked).toEqual(["login-1"]);
  });

  it("never renders a non-https link", async () => {
    mockApi({ start: () => HttpResponse.json({ login_id: "login-1", url: "javascript:alert(1)" }) });
    render(<SandboxLoginDialog onClose={() => {}} />);
    await screen.findByLabelText("Sign-in code");
    expect(screen.queryByRole("link")).toBeNull();
  });

  it("submits the code, clears the field at once, then closes and refreshes on success", async () => {
    const calls = mockApi({});
    const onClose = vi.fn();
    const onLoggedIn = vi.fn();
    const { unmount } = render(<SandboxLoginDialog onClose={onClose} onLoggedIn={onLoggedIn} />);
    await ready();

    submitCode();
    expect(codeInput().value).toBe("");
    await waitFor(() => expect(onLoggedIn).toHaveBeenCalledTimes(1));
    expect(onClose).toHaveBeenCalledTimes(1);
    expect(calls.codes).toEqual([{ loginId: "login-1", body: { code: CODE } }]);
    unmount();
    // A finished login is not cancelled, neither by closing nor by unmounting.
    expect(calls.cancels).toEqual([]);
  });

  it("sends one code for a double submit", async () => {
    const hold = gate();
    const calls = mockApi({
      code: async () => {
        await hold.opened;
        return HttpResponse.json({ ok: true });
      },
    });
    const onClose = vi.fn();
    const { container } = render(<SandboxLoginDialog onClose={onClose} />);
    await ready();

    fireEvent.change(codeInput(), { target: { value: CODE } });
    const form = container.ownerDocument.querySelector("form") as HTMLFormElement;
    fireEvent.submit(form);
    fireEvent.submit(form);
    fireEvent.click(screen.getByRole("button", { name: /submitting/i }));
    // `calls.codes` counts requests at the network boundary; wait for the login to finish before counting.
    await waitFor(() => expect(calls.codes).toHaveLength(1));
    hold.open();
    await waitFor(() => expect(onClose).toHaveBeenCalledTimes(1));
    expect(calls.codes).toHaveLength(1);
  });

  it("keeps the link and the typed code on invalid_code and the same login takes the corrected code", async () => {
    let first = true;
    const calls = mockApi({
      code: () => {
        if (first) {
          first = false;
          return err(400, "invalid_code", "The code has a space in it.");
        }
        return HttpResponse.json({ ok: true });
      },
    });
    const onLoggedIn = vi.fn();
    render(<SandboxLoginDialog onClose={() => {}} onLoggedIn={onLoggedIn} />);
    await ready();

    submitCode("bad code");
    expect(await screen.findByText("The code has a space in it.")).toBeTruthy();
    expect(screen.getByRole("link", { name: /sign in/i })).toBeTruthy();
    expect(codeInput().value).toBe("bad code");
    expect(screen.getByRole("alert").textContent).toBe("The code has a space in it.");
    // The input takes focus again once it is enabled.
    await waitFor(() => expect(document.activeElement).toBe(codeInput()));

    submitCode("good-code");
    await waitFor(() => expect(onLoggedIn).toHaveBeenCalledTimes(1));
    expect(calls.codes.map((c) => [c.loginId, c.body])).toEqual([
      ["login-1", { code: "bad code" }],
      ["login-1", { code: "good-code" }],
    ]);
    expect(calls.starts).toHaveLength(1);
  });

  it("hides link and field on login_failed and Start again fetches a new link that gets the next code", async () => {
    let first = true;
    const calls = mockApi({
      code: () => {
        if (first) {
          first = false;
          return err(422, "login_failed", "Login failed: Invalid code.");
        }
        return HttpResponse.json({ ok: true });
      },
    });
    const onLoggedIn = vi.fn();
    render(<SandboxLoginDialog onClose={() => {}} onLoggedIn={onLoggedIn} />);
    await ready();

    submitCode();
    expect(await screen.findByText("Login failed: Invalid code.")).toBeTruthy();
    expect(screen.queryByRole("link")).toBeNull();
    expect(screen.queryByLabelText("Sign-in code")).toBeNull();

    fireEvent.click(screen.getByRole("button", { name: "Start again" }));
    const link = (await screen.findByRole("link", { name: /sign in/i })) as HTMLAnchorElement;
    expect(link.getAttribute("href")).toBe(URL_TWO);
    expect(calls.starts).toHaveLength(2);
    expect(codeInput().value).toBe("");

    submitCode("second-code");
    await waitFor(() => expect(onLoggedIn).toHaveBeenCalledTimes(1));
    expect(calls.codes.map((c) => c.loginId)).toEqual(["login-1", "login-2"]);
  });

  it("restores the code and asks to press Submit again when a submit needs elevation", async () => {
    let first = true;
    const calls = mockApi({
      code: () => {
        if (first) {
          first = false;
          return err(403, "elevation_required", "Re-enter your passphrase.");
        }
        return HttpResponse.json({ ok: true });
      },
    });
    const onLoggedIn = vi.fn();
    render(<SandboxLoginDialog onClose={() => {}} onLoggedIn={onLoggedIn} />);
    await ready();

    submitCode();
    expect(await screen.findByText(ELEVATION_SUBMIT_TEXT)).toBeTruthy();
    expect(screen.queryByText(/Log in again/)).toBeNull();
    expect(screen.queryByRole("button", { name: /^Log in/ })).toBeNull();
    expect(codeInput().value).toBe(CODE);

    fireEvent.click(screen.getByRole("button", { name: "Submit" }));
    await waitFor(() => expect(onLoggedIn).toHaveBeenCalledTimes(1));
    expect(calls.codes.map((c) => c.loginId)).toEqual(["login-1", "login-1"]);
  });

  it("offers a forced login when the credential is already usable", async () => {
    const calls = mockApi({
      start: () => err(409, "sandbox_login_already_ok", "The credential is usable; send force to log in again."),
    });
    render(<SandboxLoginDialog onClose={() => {}} />);
    await screen.findByText(/credential is usable/);
    server.use(
      http.post("*/api/sandbox/login", async ({ request }) => {
        recordStart(calls, await request.json());
        return HttpResponse.json({ login_id: "login-9", url: URL_ONE });
      }),
    );
    fireEvent.click(screen.getByRole("button", { name: "Log in again" }));
    await ready();
    expect(calls.starts).toEqual([{ force: false }, { force: true }]);
  });

  // The server may have joined the dialog although the answer never came: the dialog keeps one
  // lease for every start it repeats, and leaves by it without the login id it never learned.
  it("retries a start whose answer was lost with the same lease", async () => {
    let answered = false;
    const calls = mockApi({
      start: () => {
        if (answered) return HttpResponse.json({ login_id: "login-1", lease: "lease-1", url: URL_ONE });
        answered = true;
        return HttpResponse.error();
      },
    });
    const onClose = vi.fn();
    render(<SandboxLoginDialog onClose={onClose} />);
    await screen.findByText("Network error.");
    fireEvent.click(screen.getByRole("button", { name: "Try again" }));
    await ready();
    expect(calls.startLeases).toHaveLength(2);
    expect(calls.startLeases[0]).toMatch(/^[0-9a-f]{32}$/);
    expect(calls.startLeases[1]).toBe(calls.startLeases[0]);
  });

  it("leaves by its lease when it is closed after a start whose answer was lost", async () => {
    const calls = mockApi({ start: () => HttpResponse.error() });
    const onClose = vi.fn();
    render(<SandboxLoginDialog onClose={onClose} />);
    await screen.findByText("Network error.");
    fireEvent.click(screen.getByRole("button", { name: "Cancel" }));
    expect(onClose).toHaveBeenCalledTimes(1);
    await waitFor(() => expect(calls.leaves).toEqual([calls.startLeases[0]]));
    expect(calls.cancels).toEqual([]);
  });

  it("leaves by its lease when it closed while a start's answer was lost", async () => {
    const hold = gate();
    const calls = mockApi({
      start: async () => {
        await hold.opened;
        return HttpResponse.error();
      },
    });
    const { unmount } = render(<SandboxLoginDialog onClose={() => {}} />);
    await waitFor(() => expect(calls.starts).toHaveLength(1));
    unmount();
    hold.open();
    await waitFor(() => expect(calls.leaves).toEqual([calls.startLeases[0]]));
  });

  it("cancels the running login and discards the code on Cancel", async () => {
    const calls = mockApi({});
    const onClose = vi.fn();
    render(<SandboxLoginDialog onClose={onClose} />);
    await ready();
    fireEvent.change(codeInput(), { target: { value: CODE } });
    fireEvent.click(screen.getByRole("button", { name: "Cancel" }));
    expect(onClose).toHaveBeenCalledTimes(1);
    await waitFor(() => expect(calls.cancels).toEqual(["login-1"]));
    // Only this dialog's part of the login: another dialog may share it.
    expect(calls.leases).toEqual(["lease-1"]);
    expect(calls.codes).toEqual([]);
  });

  it.each(["failed", "unknown"])(
    "ends the login after a lost answer when the exchange of that login came to %s, whatever credential exists",
    async (outcome) => {
      mockApi({ code: lostFirstAnswer(() => err(404, "login_not_found")) });
      mockOutcome(outcome);
      // A usable credential from before the login proves nothing about this exchange.
      server.use(
        http.get("*/api/sandbox/login", () =>
          HttpResponse.json({ status: { state: "ok" }, running: null, held_sessions: 0 }),
        ),
      );
      const onLoggedIn = vi.fn();
      render(<SandboxLoginDialog force onClose={() => {}} onLoggedIn={onLoggedIn} />);
      await ready();

      submitCode();
      expect(await screen.findByRole("alert")).toBeTruthy();
      fireEvent.click(screen.getByRole("button", { name: "Submit" }));
      expect(await screen.findByText(NOT_FOUND_TEXT)).toBeTruthy();
      expect(onLoggedIn).not.toHaveBeenCalled();
    },
  );

  it("ignores Cancel, the backdrop and Escape while the code is being submitted", async () => {
    const hold = gate();
    const calls = mockApi({
      code: async () => {
        await hold.opened;
        return HttpResponse.json({ ok: true });
      },
    });
    const onClose = vi.fn();
    render(<SandboxLoginDialog onClose={onClose} />);
    await ready();
    submitCode();
    await screen.findByRole("button", { name: /submitting/i });

    expect((screen.getByRole("button", { name: "Cancel" }) as HTMLButtonElement).disabled).toBe(true);
    fireEvent.click(screen.getByRole("dialog"));
    fireEvent.keyDown(document.body, { key: "Escape" });
    expect(onClose).not.toHaveBeenCalled();
    expect(calls.cancels).toEqual([]);

    hold.open();
    await waitFor(() => expect(onClose).toHaveBeenCalledTimes(1));
    expect(calls.cancels).toEqual([]);
  });

  it("cancels a login that starts after the dialog was closed", async () => {
    const hold = gate();
    const calls = mockApi({
      start: async () => {
        await hold.opened;
        return HttpResponse.json({ login_id: "login-1", url: URL_ONE });
      },
    });
    const onClose = vi.fn();
    render(<SandboxLoginDialog onClose={onClose} />);
    await waitFor(() => expect(calls.starts).toHaveLength(1));
    fireEvent.click(screen.getByRole("button", { name: "Cancel" }));
    expect(onClose).toHaveBeenCalledTimes(1);
    hold.open();
    await waitFor(() => expect(calls.cancels).toEqual(["login-1"]));
    expect(screen.queryByRole("link")).toBeNull();
  });

  it("leaves the running login with its own lease when the dialog unmounts", async () => {
    const calls = mockApi({});
    const { unmount } = render(<SandboxLoginDialog onClose={() => {}} />);
    await ready();
    unmount();
    await waitFor(() => expect(calls.cancels).toEqual(["login-1"]));
    expect(calls.leases).toEqual(["lease-1"]);
    expect(calls.codes).toEqual([]);
  });

  it("lets a pending code exchange finish when the dialog unmounts, since a cancel would kill it", async () => {
    const hold = gate();
    const calls = mockApi({
      code: async () => {
        await hold.opened;
        return HttpResponse.json({ ok: true });
      },
    });
    const onLoggedIn = vi.fn();
    const { unmount } = render(<SandboxLoginDialog onClose={() => {}} onLoggedIn={onLoggedIn} />);
    await ready();
    submitCode();
    await waitFor(() => expect(calls.codes).toHaveLength(1));
    unmount();
    hold.open();
    // The server settles an abandoned exchange itself, so the client has nothing to cancel.
    // A request sent after the unmount reaches the server after any cancel the unmount sent.
    server.use(http.get("*/sentinel", () => new HttpResponse(null, { status: 204 })));
    await fetch("/sentinel");
    expect(calls.cancels).toEqual([]);
    expect(onLoggedIn).not.toHaveBeenCalled();
  });

  it("cancels the login a refused code left running once the unmounted dialog hears the refusal", async () => {
    const hold = gate();
    const calls = mockApi({
      code: async () => {
        await hold.opened;
        return err(400, "invalid_code", "That code is not valid.");
      },
    });
    const { unmount } = render(<SandboxLoginDialog onClose={() => {}} />);
    await ready();
    submitCode();
    await waitFor(() => expect(calls.codes).toHaveLength(1));
    unmount();
    expect(calls.cancels).toEqual([]);
    hold.open();
    await waitFor(() => expect(calls.cancels).toEqual(["login-1"]));
  });

  it("keeps the code out of storage, the URL, history, the console and every other request", async () => {
    const consoleSpies = (["log", "info", "warn", "error", "debug", "trace"] as const).map((m) =>
      vi.spyOn(console, m).mockImplementation(() => {}),
    );
    const storageWrites: string[] = [];
    const setItem = vi.spyOn(Storage.prototype, "setItem").mockImplementation((key, value) => {
      storageWrites.push(`${key}=${value}`);
    });
    const historyWrites: unknown[] = [];
    const push = vi.spyOn(window.history, "pushState").mockImplementation((...a) => void historyWrites.push(a));
    const replace = vi.spyOn(window.history, "replaceState").mockImplementation((...a) => void historyWrites.push(a));
    const requests: { method: string; url: string; body: string }[] = [];
    server.events.on("request:start", async ({ request }) => {
      requests.push({ method: request.method, url: request.url, body: await request.clone().text() });
    });
    let first = true;
    mockApi({
      code: () => {
        if (first) {
          first = false;
          return err(400, "invalid_code", "The code is malformed.");
        }
        return err(422, "login_failed", "Login failed: Invalid code.");
      },
    });
    server.use(http.post("*/api/client-log", () => new HttpResponse(null, { status: 204 })));
    const before = window.location.href;

    const { container } = render(<SandboxLoginDialog onClose={() => {}} />);
    await ready();
    submitCode();
    await screen.findByText("The code is malformed.");
    submitCode();
    await screen.findByText("Login failed: Invalid code.");
    expect(window.location.href).toBe(before);
    expect(container.ownerDocument.body.innerHTML).not.toContain(CODE);

    for (const spy of consoleSpies) {
      for (const call of spy.mock.calls) expect(JSON.stringify(call)).not.toContain(CODE);
    }
    expect(storageWrites.join("\n")).not.toContain(CODE);
    expect(JSON.stringify(historyWrites)).not.toContain(CODE);
    expect(window.localStorage.getItem("sandbox-login-code")).toBeNull();
    for (const request of requests) {
      expect(request.url).not.toContain(CODE);
      if (!request.url.endsWith("/code")) expect(request.body).not.toContain(CODE);
      expect(request.url).not.toContain("client-log");
    }
    expect(requests.filter((r) => r.body.includes(CODE)).map((r) => r.method)).toEqual(["POST", "POST"]);

    server.events.removeAllListeners();
    for (const spy of consoleSpies) spy.mockRestore();
    setItem.mockRestore();
    push.mockRestore();
    replace.mockRestore();
  });
});

describe("SandboxLoginStatusRow", () => {
  const status = (state: string) =>
    server.use(
      http.get("*/api/sandbox/login", () => HttpResponse.json({ status: { state }, running: null, held_sessions: 0 })),
    );

  it("reads and logs in the profile on screen, and re-reads when the reload key changes", async () => {
    const asked: (string | null)[] = [];
    server.use(
      http.get("*/api/sandbox/login", ({ request }) => {
        asked.push(new URL(request.url).searchParams.get("profile"));
        return HttpResponse.json({ status: { state: "needed" }, running: null, held_sessions: 0 });
      }),
    );
    const calls = mockApi({});
    const { rerender } = render(<SandboxLoginStatusRow profile="work" reloadKey={0} />);
    await screen.findByText("Sandbox login: needed");
    expect(asked).toEqual(["work"]);

    rerender(<SandboxLoginStatusRow profile="work" reloadKey={1} />);
    await waitFor(() => expect(asked).toEqual(["work", "work"]));

    fireEvent.click(screen.getByRole("button", { name: "Log in" }));
    await ready();
    expect(calls.starts).toEqual([{ force: false, profile: "work" }]);
  });

  it("closes its dialog with a profile change and does not reopen it when the new status arrives", async () => {
    const hold = gate();
    server.use(
      http.get("*/api/sandbox/login", async ({ request }) => {
        if (new URL(request.url).searchParams.get("profile") === "other") await hold.opened;
        return HttpResponse.json({ status: { state: "needed" }, running: null, held_sessions: 0 });
      }),
    );
    const calls = mockApi({});
    const { rerender } = render(<SandboxLoginStatusRow profile="work" />);
    await screen.findByText("Sandbox login: needed");
    fireEvent.click(screen.getByRole("button", { name: "Log in" }));
    await ready();

    rerender(<SandboxLoginStatusRow profile="other" />);
    hold.open();
    expect(await screen.findByText("Sandbox login: needed")).toBeTruthy();
    expect(screen.queryByRole("dialog")).toBeNull();
    expect(calls.starts).toEqual([{ force: false, profile: "work" }]);
  });

  it("shows the status but no Log in button on a read-only server", async () => {
    status("needed");
    render(<SandboxLoginStatusRow readOnly />);
    expect(await screen.findByText("Sandbox login: needed")).toBeTruthy();
    expect(screen.queryByRole("button")).toBeNull();
  });
});
