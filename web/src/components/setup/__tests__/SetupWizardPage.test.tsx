// @vitest-environment jsdom
import { act, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { http, HttpResponse } from "msw";
import { setupServer } from "msw/node";
import { useState } from "react";
import { useSetupStatus } from "../../../hooks/useSetupStatus";
import { MemoryRouter } from "react-router-dom";
import { afterAll, afterEach, beforeAll, beforeEach, expect, it, vi } from "vitest";
import { resetSettingsSchemaCache, type SetupStatus, type SetupStepKey } from "../../../lib/api";
import type { SettingsFieldDescriptor } from "../../../lib/types";
import { SetupWizardPage } from "../SetupWizardPage";

// Picking a folder is the DirectoryBrowser's job; here it only needs to hand one back.
vi.mock("../../DirectoryBrowser", () => ({
  DirectoryBrowser: ({ onSelect }: { onSelect: (path: string) => void }) => (
    <button type="button" onClick={() => onSelect("/src/app")}>
      Pick /src/app
    </button>
  ),
}));

const server = setupServer();
beforeAll(() => server.listen({ onUnhandledRequest: "bypass" }));
afterEach(() => server.resetHandlers());
afterAll(() => server.close());

let patches: unknown[];
beforeEach(() => {
  resetSettingsSchemaCache();
  patches = [];
  server.use(
    http.get("*/api/settings/schema", () => HttpResponse.json([])),
    http.get("*/api/settings", () => HttpResponse.json({})),
    http.get("*/api/telemetry/status", () =>
      HttpResponse.json({ enabled: false, responded: false, do_not_track: false }),
    ),
    http.get("*/api/themes", () => HttpResponse.json([{ name: "empire", label: "empire" }])),
    http.get("*/api/agents", () => HttpResponse.json([])),
    http.get("*/api/setup/runtimes", () => HttpResponse.json([])),
    http.get("*/api/projects", () => HttpResponse.json([])),
    http.patch("*/api/setup", async ({ request }) => {
      patches.push(await request.json());
      return new HttpResponse(null, { status: 204 });
    }),
  );
});

const FIELD: SettingsFieldDescriptor = {
  section: "worktree",
  field: "enabled",
  category: "worktree",
  label: "Use worktrees",
  description: "",
  widget: { kind: "toggle" },
  web_write: { policy: "allow" },
  profile_overridable: true,
  validation: { rule: "bool" },
  advanced: false,
};

const KEYS: SetupStepKey[] = [
  "theme_telemetry",
  "agents",
  "project",
  "worktrees",
  "sandbox",
  "notifications",
  "first_session",
];
const status = (configured: SetupStepKey[] = []): SetupStatus => ({
  finished: false,
  deferred: false,
  banner_dismissed: false,
  tmux: true,
  git: true,
  access: { serve_mode: "local" },
  agent_hooks_acknowledged: true,
  steps: KEYS.map((key) => ({
    key,
    required: key === "agents",
    configured: configured.includes(key),
    confirmed: false,
    skipped: false,
  })),
});

/** Settings-backed steps keep Next disabled until saved settings load. */
async function enabled(name: string) {
  const button = screen.getByRole("button", { name }) as HTMLButtonElement;
  await waitFor(() => expect(button.disabled).toBe(false));
  return button;
}

function renderPage(current: SetupStatus, entry = "/setup") {
  const onLeave = vi.fn();
  const { unmount } = render(
    <MemoryRouter initialEntries={[entry]}>
      <SetupWizardPage status={current} about={null} profile="" refresh={async () => current} onLeave={onLeave} />
    </MemoryRouter>,
  );
  return { onLeave, unmount };
}

it("opens on the first open step and never offers Skip on the required Agents step", () => {
  renderPage(status(["theme_telemetry"]));
  expect(screen.getByRole("heading", { name: "Agents" })).toBeTruthy();
  expect(screen.queryByRole("button", { name: "Skip for now" })).toBeNull();
  expect(screen.getByText("Required to start Sessions")).toBeTruthy();
  expect((screen.getByRole("button", { name: "Next" }) as HTMLButtonElement).disabled).toBe(true);
});

it("Skip records the step and moves on", async () => {
  renderPage(status(["agents"]), "/setup?step=sandbox");
  fireEvent.click(screen.getByRole("button", { name: "Skip for now" }));
  await waitFor(() => expect(patches).toEqual([{ skip_step: "sandbox" }]));
  expect(await screen.findByRole("heading", { name: "Notifications and access" })).toBeTruthy();
});

it("Start session sends the user back to the open required step instead of finishing", async () => {
  const { onLeave } = renderPage(status(), "/setup?step=first_session");
  fireEvent.click(await enabled("Start session"));
  expect(await screen.findByRole("alert")).toBeTruthy();
  expect(screen.getByRole("heading", { name: "Agents" })).toBeTruthy();
  expect(patches).not.toContainEqual({ finished: true });
  expect(onLeave).not.toHaveBeenCalled();
});

it("Start session finishes setup and opens the new-session form in the first session's folder", async () => {
  const { onLeave } = renderPage({ ...status(["agents"]), project_path: "/src/app" }, "/setup?step=first_session");
  expect(screen.getByText("/src/app")).toBeTruthy();
  expect(screen.queryByRole("textbox")).toBeNull();
  fireEvent.click(await enabled("Start session"));
  await waitFor(() => expect(onLeave).toHaveBeenCalled());
  expect(patches).toEqual([{ finished: true }]);
  expect(onLeave).toHaveBeenCalledWith({ path: "/src/app" });
});

it("a Project added during setup becomes where the first session starts", async () => {
  server.use(
    http.get("*/api/projects", () => HttpResponse.json([])),
    http.post("*/api/projects", () => HttpResponse.json({ ok: true })),
  );
  renderPage(status(["agents"]), "/setup?step=project");
  fireEvent.click(await screen.findByRole("button", { name: "Pick /src/app" }));
  await waitFor(() => expect(patches).toContainEqual({ project_path: "/src/app" }));
});

it("the wizard waits for the Project to be added and its folder saved, and reports a failed save", async () => {
  let created: (() => void) | undefined;
  let saved: (() => void) | undefined;
  server.use(
    http.post("*/api/projects", async () => {
      await new Promise<void>((r) => (created = r));
      return HttpResponse.json({ ok: true });
    }),
    http.patch("*/api/setup", async () => {
      await new Promise<void>((r) => (saved = r));
      return HttpResponse.json({ message: "disk full" }, { status: 500 });
    }),
  );
  renderPage(status(["agents"]), "/setup?step=project");
  const next = () => (screen.getByRole("button", { name: "Next" }) as HTMLButtonElement).disabled;
  fireEvent.click(await screen.findByRole("button", { name: "Pick /src/app" }));
  await waitFor(() => expect(created).toBeDefined());
  expect(next()).toBe(true);
  created!();
  await waitFor(() => expect(saved).toBeDefined());
  expect(next()).toBe(true);
  saved!();
  expect((await screen.findByRole("alert")).textContent).toMatch(/disk full|Couldn't save this Project/);
  await waitFor(() => expect(next()).toBe(false));
});

it("Start session locks Go to dashboard while it saves", async () => {
  let release!: () => void;
  server.use(
    http.patch("*/api/setup", async ({ request }) => {
      patches.push(await request.json());
      await new Promise<void>((r) => (release = r));
      return new HttpResponse(null, { status: 204 });
    }),
  );
  renderPage({ ...status(["agents"]), project_path: "/src/app" }, "/setup?step=first_session");
  fireEvent.click(await enabled("Start session"));
  await waitFor(() => expect(patches).toEqual([{ finished: true }]));
  expect((screen.getByRole("button", { name: /Go to dashboard/ }) as HTMLButtonElement).disabled).toBe(true);
  release();
});

it.each([
  { name: "no Project", project: {}, scratch: true },
  { name: "a Project step kept at its defaults", project: { configured: true, confirmed: true }, scratch: true },
  { name: "a registered Project", project: { configured: true }, scratch: false },
])("with $name, Start session starts in a scratch folder only when there is no repo", async ({ project, scratch }) => {
  // A repo with no recorded folder opens the form's picker rather than a remembered project.
  const current = status(["agents"]);
  current.steps = current.steps.map((s) => (s.key === "project" ? { ...s, ...project } : s));
  const { onLeave } = renderPage(current, "/setup?step=first_session");
  expect(screen.queryByText(/starts in a scratch folder/) !== null).toBe(scratch);
  fireEvent.click(await enabled("Start session"));
  await waitFor(() => expect(onLeave).toHaveBeenCalled());
  expect(onLeave).toHaveBeenCalledWith(scratch ? { scratch: true } : { initialTab: "recent" });
});

it.each([
  { name: "approved", reply: () => new HttpResponse(null, { status: 204 }), note: "agent hooks" },
  {
    name: "passphrase needed",
    reply: () =>
      HttpResponse.json(
        { error: "elevation_required" },
        { status: 403, headers: { "AoE-Error-Code": "elevation_required" } },
      ),
    note: "Confirm your passphrase, then allow again.",
  },
  {
    name: "refused",
    reply: () => HttpResponse.json({ error: "read_only", message: "This dashboard is read-only." }, { status: 403 }),
    note: "This dashboard is read-only.",
  },
])("Allow on the first-session step approves hooks through the elevated route: $name", async ({ reply, note }) => {
  const approvals: string[] = [];
  server.use(
    http.post("*/api/hooks/approve", ({ request }) => {
      approvals.push(request.method);
      return reply();
    }),
  );
  renderPage({ ...status(["agents"]), agent_hooks_acknowledged: false }, "/setup?step=first_session");
  expect(screen.getByRole("note").textContent).toContain("agent hooks");
  fireEvent.click(screen.getByRole("button", { name: "Allow" }));
  await waitFor(() => expect(approvals).toEqual(["POST"]));
  await waitFor(() => expect(screen.getByRole("note").textContent).toContain(note));
  expect(patches).toEqual([]);
});

it("Skip on the first-session step finishes setup without opening the form", async () => {
  const { onLeave } = renderPage(status(["agents"]), "/setup?step=first_session");
  fireEvent.click(screen.getByRole("button", { name: "Skip for now" }));
  await waitFor(() => expect(onLeave).toHaveBeenCalled());
  expect(patches).toEqual([{ skip_step: "first_session" }, { finished: true }]);
  expect(onLeave).toHaveBeenCalledWith(undefined);
});

const without = (current: SetupStatus, ...keys: SetupStepKey[]): SetupStatus => ({
  ...current,
  steps: current.steps.filter((s) => !keys.includes(s.key)),
});

it.each([
  {
    name: "a step dropped before it",
    from: status(["agents"]),
    to: without(status(["agents"]), "worktrees"),
    on: "first_session",
    shows: "First session",
  },
  {
    name: "a step inserted before it",
    from: without(status(["agents"]), "worktrees"),
    to: status(["agents"]),
    on: "sandbox",
    shows: "Sandbox",
  },
  {
    name: "the step itself dropped",
    from: status(["agents"]),
    to: without(status(["agents"]), "worktrees"),
    on: "worktrees",
    shows: "Sandbox",
  },
])("a status refresh with $name keeps the wizard on a step", async ({ from, to, on, shows }) => {
  const page = (current: SetupStatus) => (
    <MemoryRouter initialEntries={[`/setup?step=${on}`]}>
      <SetupWizardPage status={current} about={null} profile="" refresh={async () => current} onLeave={vi.fn()} />
    </MemoryRouter>
  );
  const { rerender } = render(page(from));
  rerender(page(to));
  expect(await screen.findByRole("heading", { name: shows })).toBeTruthy();
});

it("Next moves to a step the refresh after its save inserted", async () => {
  const before = without(status(["agents"]), "worktrees");
  const after = status(["agents"]);
  function Harness() {
    const [current, setCurrent] = useState(before);
    const refresh = async () => {
      setCurrent(after);
      return after;
    };
    return <SetupWizardPage status={current} about={null} profile="" refresh={refresh} onLeave={vi.fn()} />;
  }
  render(
    <MemoryRouter initialEntries={["/setup?step=project"]}>
      <Harness />
    </MemoryRouter>,
  );
  fireEvent.click(await enabled("Next"));
  expect(await screen.findByRole("heading", { name: "Worktrees" })).toBeTruthy();
});

it("Next on the last configuration step keeps its defaults and moves to the first session", async () => {
  renderPage(status(["agents"]), "/setup?step=notifications");
  fireEvent.click(await enabled("Next"));
  expect(await screen.findByRole("heading", { name: "First session" })).toBeTruthy();
  expect(patches).toEqual([{ confirm_step: "notifications" }]);
});

it("the Access section names the origin the user is on, and a tunnel only as the remote address", async () => {
  const tunnel = "https://aoe.example.trycloudflare.com";
  renderPage(
    { ...status(["agents"]), access: { serve_mode: "tunnel", tunnel_url: tunnel } },
    "/setup?step=notifications",
  );
  const text = (await screen.findByRole("heading", { name: "Access" })).closest("section")?.textContent ?? "";
  expect(text).toContain(`You're on ${window.location.origin}`);
  expect(text).toContain(`Remotely it's at ${tunnel}`);
});

it("Go to dashboard defers setup so / stops redirecting", async () => {
  const { onLeave } = renderPage(status());
  fireEvent.click(screen.getAllByRole("button", { name: /Go to dashboard/ })[0]!);
  await waitFor(() => expect(onLeave).toHaveBeenCalled());
  expect(patches).toEqual([{ deferred: true }]);
});

type StepDelta = { skip_step?: string; confirm_step?: string; unskip_step?: string };

/** A mock `/api/setup` that applies step deltas like the Daemon; `hold` delays one PATCH before it applies. */
function deltaServer(initial: SetupStatus) {
  const state = { status: initial, saved: false, hold: undefined as ((body: StepDelta) => boolean) | undefined };
  const release = { held: undefined as (() => void) | undefined };
  server.use(
    http.patch("*/api/setup", async ({ request }) => {
      const body = (await request.json()) as StepDelta;
      patches.push(body);
      if (state.hold?.(body)) {
        state.hold = undefined;
        await new Promise<void>((resolve) => (release.held = resolve));
      }
      state.status = {
        ...state.status,
        steps: state.status.steps.map((s) => {
          const confirmed = s.key === body.confirm_step || (s.confirmed && s.key !== body.skip_step);
          const skipped =
            s.key === body.skip_step || (s.skipped && s.key !== body.confirm_step && s.key !== body.unskip_step);
          return { ...s, confirmed, skipped, configured: s.configured || confirmed };
        }),
      };
      return new HttpResponse(null, { status: 204 });
    }),
  );
  function Harness() {
    const [current, setCurrent] = useState(state.status);
    const refresh = async () => {
      setCurrent(state.status);
      return state.status;
    };
    return <SetupWizardPage status={current} about={null} profile="" refresh={refresh} onLeave={() => {}} />;
  }
  return { state, release, Harness };
}

it("keeps earlier skips and confirmations as later steps are saved", async () => {
  const { state, Harness } = deltaServer(status(["agents"]));
  render(
    <MemoryRouter initialEntries={["/setup?step=project"]}>
      <Harness />
    </MemoryRouter>,
  );
  fireEvent.click(await enabled("Next"));
  await screen.findByRole("heading", { name: "Worktrees" });
  fireEvent.click(screen.getByRole("button", { name: "Skip for now" }));
  await screen.findByRole("heading", { name: "Sandbox" });
  fireEvent.click(await enabled("Next"));
  await screen.findByRole("heading", { name: "Notifications and access" });
  expect(patches).toEqual([{ confirm_step: "project" }, { skip_step: "worktrees" }, { confirm_step: "sandbox" }]);
  const flags = (key: SetupStepKey) => state.status.steps.find((s) => s.key === key);
  expect(flags("project")?.confirmed && flags("sandbox")?.confirmed && flags("worktrees")?.skipped).toBe(true);
});

it("a late un-skip from a save doesn't erase a skip made on another step meanwhile", async () => {
  const initial = status(["agents"]);
  initial.steps = initial.steps.map((s) => (s.key === "worktrees" ? { ...s, skipped: true } : s));
  const { state, release, Harness } = deltaServer(initial);
  server.use(
    http.get("*/api/settings/schema", () => HttpResponse.json([FIELD])),
    http.patch("*/api/settings", () => {
      state.status = {
        ...state.status,
        steps: state.status.steps.map((s) => (s.key === "worktrees" ? { ...s, configured: true } : s)),
      };
      return new HttpResponse(null, { status: 204 });
    }),
  );
  state.hold = (body) => Object.keys(body).length > 0 && body.skip_step === undefined;
  render(
    <MemoryRouter initialEntries={["/setup?step=worktrees"]}>
      <Harness />
    </MemoryRouter>,
  );
  fireEvent.click(await screen.findByRole("switch"));
  await waitFor(() => expect(release.held).toBeDefined());

  fireEvent.click(screen.getAllByRole("button", { name: /Sandbox/ })[0]!);
  await screen.findByRole("heading", { name: "Sandbox" });
  fireEvent.click(screen.getByRole("button", { name: "Skip for now" }));
  await screen.findByRole("heading", { name: "Notifications and access" });
  await act(async () => release.held!());

  await waitFor(() => expect(patches).toHaveLength(2));
  await waitFor(() => {
    const skipped = state.status.steps.filter((s) => s.skipped).map((s) => s.key);
    expect(skipped).toEqual(["sandbox"]);
  });
});

it("stays on the step and reports it when keeping the defaults fails to save", async () => {
  server.use(http.patch("*/api/setup", () => HttpResponse.json({ message: "Disk full" }, { status: 500 })));
  renderPage(status(["agents"]), "/setup?step=sandbox");
  fireEvent.click(await enabled("Next"));
  expect((await screen.findByRole("alert")).textContent).toBe("Disk full");
  expect(screen.getByRole("heading", { name: "Sandbox" })).toBeTruthy();
});

it("telemetry waits for the saved choice, then Next saves it instead of confirming the step", async () => {
  let answer!: () => void;
  const consent: unknown[] = [];
  server.use(
    http.get(
      "*/api/telemetry/status",
      () =>
        new Promise<Response>(
          (resolve) =>
            (answer = () => resolve(HttpResponse.json({ enabled: true, responded: true, do_not_track: false }))),
        ),
    ),
    http.post("*/api/telemetry/consent", async ({ request }) => {
      consent.push(await request.json());
      return HttpResponse.json({ enabled: true, responded: true, do_not_track: false });
    }),
  );
  renderPage(status(["agents"]), "/setup?step=theme_telemetry");
  await waitFor(() => expect(answer).toBeDefined());
  expect(screen.getByText("Loading your current choice…")).toBeTruthy();
  expect((screen.getByRole("button", { name: "Next" }) as HTMLButtonElement).disabled).toBe(true);

  await act(async () => answer());
  const sharing = await screen.findByRole("radio", { name: /Share anonymous usage counts/ });
  expect((sharing as HTMLInputElement).checked).toBe(true);
  fireEvent.click(await enabled("Next"));
  await screen.findByRole("heading", { name: "Agents" });
  expect(consent).toEqual([{ enabled: true }]);
  expect(patches).toEqual([]);
});

it("a failed telemetry read offers a retry and keeps Next disabled", async () => {
  let fail = true;
  server.use(
    http.get("*/api/telemetry/status", () =>
      fail
        ? new HttpResponse(null, { status: 500 })
        : HttpResponse.json({ enabled: false, responded: true, do_not_track: false }),
    ),
  );
  renderPage(status(["agents"]), "/setup?step=theme_telemetry");
  expect((await screen.findByRole("alert")).textContent).toContain("Couldn't load your current choice");
  expect((screen.getByRole("button", { name: "Next" }) as HTMLButtonElement).disabled).toBe(true);
  fail = false;
  fireEvent.click(screen.getByRole("button", { name: "Check again" }));
  expect(await screen.findByRole("radio", { name: /Not now/ })).toBeTruthy();
  expect((screen.getByRole("button", { name: "Next" }) as HTMLButtonElement).disabled).toBe(false);
});

it("a failed settings read offers a retry instead of showing defaults as the saved choices", async () => {
  let fail = true;
  server.use(
    http.get("*/api/settings", () => (fail ? new HttpResponse(null, { status: 500 }) : HttpResponse.json({}))),
  );
  renderPage(status(["agents"]), "/setup?step=worktrees");
  expect((await screen.findByRole("alert")).textContent).toContain("Couldn't load your settings");
  expect((screen.getByRole("button", { name: "Next" }) as HTMLButtonElement).disabled).toBe(true);
  fail = false;
  fireEvent.click(screen.getByRole("button", { name: "Check again" }));
  await enabled("Next");
  expect(screen.queryByRole("alert")).toBeNull();
});

it("a failed schema read offers a retry instead of a step with no fields", async () => {
  let fail = true;
  let release: (() => void) | undefined;
  server.use(
    http.get("*/api/settings/schema", async () => {
      if (fail) return new HttpResponse(null, { status: 500 });
      await new Promise<void>((resolve) => (release = resolve));
      return HttpResponse.json([FIELD]);
    }),
  );
  renderPage(status(["agents"]), "/setup?step=worktrees");
  expect((await screen.findByRole("alert")).textContent).toContain("Couldn't load the settings for this step");
  const next = screen.getByRole("button", { name: "Next" }) as HTMLButtonElement;
  expect(next.disabled).toBe(true);
  fail = false;
  fireEvent.click(screen.getByRole("button", { name: "Check again" }));
  await waitFor(() => expect(release).toBeDefined());
  // The retry is still out: confirming now would accept defaults the user never saw.
  expect(next.disabled).toBe(true);
  await act(async () => release!());
  await enabled("Next");
  expect(screen.getByText(FIELD.label)).toBeTruthy();
  expect(screen.queryByRole("alert")).toBeNull();
});

it("stays on setup when the reload after Go to dashboard fails", async () => {
  const onLeave = vi.fn();
  render(
    <MemoryRouter initialEntries={["/setup"]}>
      <SetupWizardPage
        status={status(["agents"])}
        about={null}
        profile=""
        refresh={async () => null}
        onLeave={onLeave}
      />
    </MemoryRouter>,
  );
  fireEvent.click(screen.getAllByRole("button", { name: /Go to dashboard/ })[0]!);
  expect((await screen.findByRole("alert")).textContent).toContain("couldn't reload setup");
  expect(patches).toEqual([{ deferred: true }]);
  expect(onLeave).not.toHaveBeenCalled();
});

/** Hands each `AbortSignal.timeout` a signal that `expire` aborts, standing in for the request deadline. */
function controlTimeouts() {
  const pending: AbortController[] = [];
  const spy = vi.spyOn(AbortSignal, "timeout").mockImplementation(() => {
    const controller = new AbortController();
    pending.push(controller);
    return controller.signal;
  });
  return { expire: () => pending.splice(0).forEach((c) => c.abort()), restore: () => spy.mockRestore() };
}

/** The wizard wired to the real setup status hook, as App wires it. */
function LiveSetup({ onLeave }: { onLeave: () => void }) {
  const setup = useSetupStatus(true);
  if (!setup.status) return null;
  return <SetupWizardPage status={setup.status} about={null} profile="" refresh={setup.refresh} onLeave={onLeave} />;
}

it(
  "a stalled reload after Go to dashboard times out, reports it, and frees the wizard",
  { timeout: 3000 },
  async () => {
    const timeouts = controlTimeouts();
    try {
      let reads = 0;
      let started!: () => void;
      const reloadStarted = new Promise<void>((resolve) => (started = resolve));
      server.use(
        http.get("*/api/setup", () => {
          if (++reads !== 2) return HttpResponse.json(status(["agents"]));
          started();
          return new Promise<Response>(() => {});
        }),
      );
      const onLeave = vi.fn();
      render(
        <MemoryRouter initialEntries={["/setup"]}>
          <LiveSetup onLeave={onLeave} />
        </MemoryRouter>,
      );
      await screen.findByRole("heading", { name: "Theme and telemetry" });
      const skip = await enabled("Skip for now");
      const leave = () => fireEvent.click(screen.getAllByRole("button", { name: /Go to dashboard/ })[0]!);

      leave();
      await reloadStarted;
      expect(skip.disabled).toBe(true);
      timeouts.expire();
      expect((await screen.findByRole("alert")).textContent).toBe("Saved, but couldn't reload setup. Try again.");
      await enabled("Skip for now");
      await enabled("Next");
      expect(onLeave).not.toHaveBeenCalled();

      leave();
      await waitFor(() => expect(onLeave).toHaveBeenCalledOnce());
      expect(patches).toEqual([{ deferred: true }, { deferred: true }]);
    } finally {
      timeouts.restore();
    }
  },
);

it("a stalled Skip times out, reports it, and frees the wizard", { timeout: 3000 }, async () => {
  const timeouts = controlTimeouts();
  try {
    let started!: () => void;
    const skipStarted = new Promise<void>((resolve) => (started = resolve));
    server.use(
      http.patch("*/api/setup", () => {
        started();
        return new Promise<Response>(() => {});
      }),
    );
    renderPage(status(["agents"]), "/setup?step=sandbox");
    fireEvent.click(await enabled("Skip for now"));
    await skipStarted;
    expect((screen.getByRole("button", { name: "Skip for now" }) as HTMLButtonElement).disabled).toBe(true);
    timeouts.expire();
    expect((await screen.findByRole("alert")).textContent).toBe("Couldn't skip this step.");
    await enabled("Skip for now");
    await enabled("Next");
    expect(screen.getByRole("heading", { name: "Sandbox" })).toBeTruthy();
  } finally {
    timeouts.restore();
  }
});

const agent = (name: string) => ({
  name,
  display_name: name,
  kind: "builtin",
  installed: true,
  acp_capable: true,
  acp_installed: true,
  acp_allowed: false,
  install_hint: "",
});

/** Agents step with claude, codex and gemini; saving gemini is rejected. */
function agentPicks() {
  const committed: unknown[] = [];
  const current = status(["agents"]);
  const refresh = { hold: false, release: undefined as (() => void) | undefined };
  server.use(
    http.get("*/api/agents", () => HttpResponse.json(["claude", "codex", "gemini"].map(agent))),
    http.get("*/api/settings", () => HttpResponse.json(committed.at(-1) ?? {})),
    http.patch("*/api/settings", async ({ request }) => {
      const body = (await request.json()) as { session: { default_tool: string } };
      if (body.session.default_tool === "gemini") return HttpResponse.json({ error: "invalid" }, { status: 400 });
      committed.push(body);
      return new HttpResponse(null, { status: 204 });
    }),
  );
  render(
    <MemoryRouter initialEntries={["/setup?step=agents"]}>
      <SetupWizardPage
        status={current}
        about={null}
        profile=""
        refresh={async () => {
          if (refresh.hold) {
            refresh.hold = false;
            await new Promise<void>((resolve) => (refresh.release = resolve));
          }
          return current;
        }}
        onLeave={() => {}}
      />
    </MemoryRouter>,
  );
  const radio = (name: string) => screen.getByRole("radio", { name: new RegExp(`^${name}`) }) as HTMLInputElement;
  return { committed, refresh, radio };
}

it("a slow status read after an older save doesn't make a failed pick roll back to it", async () => {
  const { committed, refresh, radio } = agentPicks();
  await screen.findByRole("radio", { name: /^claude/ });
  refresh.hold = true;
  fireEvent.click(radio("claude"));
  await waitFor(() => expect(refresh.release).toBeDefined());
  fireEvent.click(radio("codex"));
  await waitFor(() => expect(committed).toHaveLength(2));
  await act(async () => refresh.release!());

  fireEvent.click(radio("gemini"));
  await waitFor(() => expect(radio("codex").checked).toBe(true));
});

it("a failed pick rolls back to the older pick that saved", async () => {
  const { committed, radio } = agentPicks();
  fireEvent.click(await screen.findByRole("radio", { name: /^claude/ }));
  await waitFor(() => expect(committed).toHaveLength(1));
  fireEvent.click(radio("gemini"));
  await waitFor(() => expect(radio("claude").checked).toBe(true));
});

/**
 * Notifications step with `notify_on_waiting` and `notify_on_idle` toggles. Saving `notify_on_waiting` gets `enabledReply`; the
 * re-read that follows is held and answers `reread`. `read` resolves once that answer is parsed and
 * every microtask after it, including the wizard's, has run.
 */
function heldReread(enabledReply: () => Response, reread: Record<string, unknown>) {
  const committed: unknown[] = [];
  const reads = { count: 0, release: undefined as (() => void) | undefined };
  server.use(
    http.get("*/api/settings/schema", () =>
      HttpResponse.json([
        { ...FIELD, section: "web", category: "web", field: "notify_on_waiting", label: "Needs you" },
        { ...FIELD, section: "web", category: "web", field: "notify_on_idle", label: "Finishes" },
      ]),
    ),
    http.get("*/api/settings", async () => {
      if (++reads.count !== 2) return HttpResponse.json({ web: { notify_on_waiting: false, notify_on_idle: false } });
      await new Promise<void>((resolve) => (reads.release = resolve));
      return HttpResponse.json({ web: reread });
    }),
    http.patch("*/api/settings", async ({ request }) => {
      const body = (await request.json()) as { web: Record<string, unknown> };
      if ("notify_on_waiting" in body.web) return enabledReply();
      committed.push(body);
      return new HttpResponse(null, { status: 204 });
    }),
  );
  let parsed!: () => void;
  const read = new Promise<void>((resolve) => (parsed = resolve));
  const realFetch = globalThis.fetch;
  const fetchSpy = vi.spyOn(globalThis, "fetch").mockImplementation(async (...args) => {
    const res = await realFetch(...args);
    if (reads.count !== 2 || (args[1]?.method ?? "GET") !== "GET") return res;
    const json = res.json.bind(res);
    res.json = () => json().finally(() => setTimeout(parsed));
    return res;
  });

  /** Saves `notify_on_waiting`, then commits `notify_on_idle` while the re-read is held, then releases it. */
  const race = async () => {
    renderPage(status(["agents"]), "/setup?step=notifications");
    await enabled("Next");
    const [enabledSwitch, cleanup] = screen.getAllByRole("switch");
    fireEvent.click(enabledSwitch!);
    await waitFor(() => expect(reads.release).toBeDefined());
    fireEvent.click(cleanup!);
    await waitFor(() => expect(committed).toEqual([{ web: { notify_on_idle: true } }]));
    await waitFor(() => expect(cleanup!.getAttribute("aria-checked")).toBe("true"));
    await act(async () => {
      reads.release!();
      await read;
    });
    return { enabledSwitch: enabledSwitch!, cleanup: cleanup! };
  };
  return { race, restore: () => fetchSpy.mockRestore() };
}

it("a stale read after a rejected save doesn't undo a newer save that committed", async () => {
  const { race, restore } = heldReread(() => HttpResponse.json({ error: "invalid" }, { status: 400 }), {
    notify_on_waiting: false,
    notify_on_idle: false,
  });
  try {
    const { cleanup } = await race();
    expect(cleanup.getAttribute("aria-checked")).toBe("true");
  } finally {
    restore();
  }
});

it("an uncertain save that landed shows its value even after another field saves", async () => {
  const { race, restore } = heldReread(() => HttpResponse.json({ error: "boom" }, { status: 500 }), {
    notify_on_waiting: true,
    notify_on_idle: true,
  });
  try {
    const { enabledSwitch } = await race();
    // No passphrase prompt replaced the footer.
    expect(screen.getByRole("button", { name: "Next" })).toBeTruthy();
    expect(enabledSwitch.getAttribute("aria-checked")).toBe("true");
  } finally {
    restore();
  }
});

it.each([
  {
    radio: "Default Agent",
    step: "agents",
    section: "session",
    field: "default_tool",
    picks: ["claude", "codex", "gemini"],
    names: [/^claude/, /^codex/, /^gemini/],
  },
  {
    radio: "Default view",
    step: "agents",
    section: "acp",
    field: "structured_view",
    picks: ["structured", "terminal", "off"],
    names: [/^Structured view/, /^Terminal view/, /^Terminal only/],
  },
  {
    radio: "Runtime",
    step: "sandbox",
    section: "sandbox",
    field: "container_runtime",
    picks: ["docker", "podman", "apple_container"],
    names: [/^Docker/, /^Podman/, /^Apple Container/],
  },
])(
  "$radio: a pick stored despite a 500 shows after the re-read and is what a rejected pick rolls back to",
  async ({ step, section, field, picks, names }) => {
    const [original, uncertain, rejected] = picks as [string, string, string];
    const [originalName, uncertainName, rejectedName] = names as [RegExp, RegExp, RegExp];
    let stored = original;
    const reads = { count: 0 };
    server.use(
      http.get("*/api/agents", () => HttpResponse.json(["claude", "codex", "gemini"].map(agent))),
      http.get("*/api/setup/runtimes", () =>
        HttpResponse.json(
          ["docker", "podman", "apple_container"].map((kind) => ({
            kind,
            installed: true,
            running: true,
            start_command: "",
          })),
        ),
      ),
      http.get("*/api/settings", () => {
        reads.count++;
        return HttpResponse.json({ [section]: { [field]: stored } });
      }),
      http.patch("*/api/settings", async ({ request }) => {
        const value = ((await request.json()) as Record<string, Record<string, string>>)[section]![field]!;
        if (value === rejected) return HttpResponse.json({ error: "invalid" }, { status: 400 });
        stored = value;
        return value === uncertain ? HttpResponse.json({ error: "boom" }, { status: 500 }) : new HttpResponse(null);
      }),
    );
    renderPage(status(["agents"]), `/setup?step=${step}`);
    const radio = (name: RegExp) => screen.getByRole("radio", { name }) as HTMLInputElement;
    await waitFor(() => expect(radio(originalName).checked).toBe(true));

    fireEvent.click(radio(uncertainName));
    await waitFor(() => expect(reads.count).toBe(2));
    await waitFor(() => expect(radio(uncertainName).checked).toBe(true));

    fireEvent.click(radio(rejectedName));
    await waitFor(() => expect(reads.count).toBe(3));
    await waitFor(() => expect(radio(uncertainName).checked).toBe(true));
    expect(radio(originalName).checked).toBe(false);
  },
);
