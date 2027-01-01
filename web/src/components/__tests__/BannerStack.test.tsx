// @vitest-environment jsdom

import { afterEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";

import type { UpdateStatus } from "../../lib/api";
import type { PushHealth } from "../../lib/pushHealth";
import type { ConnectionBannerState } from "../../hooks/useConnectionBanner";

vi.mock("../../lib/api", () => ({
  fetchSpeech: async () => null,
  fetchUpdateStatus: vi.fn(),
  fetchAbout: vi.fn(),
  dismissUpdate: () => Promise.resolve(true),
  fetchSandboxImageStatus: () => Promise.resolve(null),
}));

let pushHealth: PushHealth = "healthy";
vi.mock("../../hooks/usePushSubscription", () => ({
  usePushSubscription: () => ({ state: { kind: "off" }, health: pushHealth, enable: vi.fn() }),
}));

let forced: {
  connection: ConnectionBannerState | null;
  dashboard: boolean;
  update: boolean;
  sandbox: boolean;
  replaced?: boolean;
  restartRequested?: boolean;
};
vi.mock("../../hooks/useConnectionBanner", async (importOriginal) => {
  const mod = await importOriginal<typeof import("../../hooks/useConnectionBanner")>();
  return { ...mod, useConnectionBanner: () => forced.connection };
});
vi.mock("../../hooks/useAboutWatch", () => ({
  useAboutWatch: () => ({
    dashboardVersion: forced.dashboard ? "1.22.3" : null,
    replaced: forced.replaced
      ? {
          status: {
            report_id: 7,
            app_version: "1.23.0",
            build_version: "1.23.0-new",
            schema_version: 3,
            daemon_build_version: "1.22.1-old",
            daemon_schema_version: 3,
            can_restart: true,
            restarting: false,
            restart_failure: null,
          },
          daemonVersion: "1.22.1",
          restartable: true,
        }
      : null,
    restartRequested: forced.restartRequested ?? false,
    restartAccepted: () => {},
    refresh: () => Promise.resolve(null),
  }),
}));
vi.mock("../../hooks/useUpdateBanner", async (importOriginal) => {
  const mod = await importOriginal<typeof import("../../hooks/useUpdateBanner")>();
  return {
    ...mod,
    useUpdateBanner: () => (forced.update ? { status: status(), dismiss: () => {} } : null),
  };
});

vi.mock("../../hooks/useSandboxImageBanner", async (importOriginal) => {
  const mod = await importOriginal<typeof import("../../hooks/useSandboxImageBanner")>();
  return {
    ...mod,
    useSandboxImageBanner: () => ({
      view: forced.sandbox ? { kind: "available", image: "img", onUpdate: () => {}, onDismiss: () => {} } : null,
      running: null,
    }),
  };
});

vi.mock("../../lib/platform", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../../lib/platform")>()),
  installHint: () => null,
}));

import { BannerStack as Stack } from "../BannerStack";
import { ErrorAnnouncer, ErrorCount } from "../ErrorBar";
import { SandboxImageProvider } from "../SandboxImageProvider";
import { useAboutWatch } from "../../hooks/useAboutWatch";
import { TerminalComposeSheet } from "../TerminalComposeSheet";
import { shellComposeDrafts } from "../../lib/terminalComposeDrafts";
import { setAuthLockout, setServerDown } from "../../lib/connectionState";
import { addError, clearErrors, dismissSessionErrors, setErrorsOpen, setErrorsSession } from "../../lib/errorLog";

function BannerStack(props: Partial<Parameters<typeof Stack>[0]>) {
  return (
    <SandboxImageProvider>
      <Stack about={useAboutWatch()} onRetryConnection={() => {}} {...props} />
    </SandboxImageProvider>
  );
}

function status(): UpdateStatus {
  return {
    update_check_mode: "notify",
    current_version: "1.0.0",
    latest_version: "1.1.0",
    update_available: true,
    release_url: null,
    error: null,
    dismissed_version: null,
  };
}

const NAMES: [RegExp, string][] = [
  [/Daemon unreachable/, "disconnected"],
  [/Restarting the Daemon/, "restarting"],
  [/Too many failed attempts/, "auth lockout"],
  [/server's settings/, "server settings"],
  [/Out of date/i, "out of date"],
  [/Dashboard updated/, "dashboard updated"],
  [/Reconnected/, "reconnected"],
  [/Sandbox image/, "sandbox image"],
  [/Update available/, "update available"],
  [/Notifications stopped/, "push"],
];

function shown(container: HTMLElement): string[] {
  // Top-level banners only; a banner's own copy feedback is a status region inside it.
  const top =
    ':scope > [role="alert"], :scope > [role="status"], :scope > [role="region"], :scope > [data-testid="sandbox-image-banner"]';
  return Array.from(container.querySelectorAll(top)).map((el) => {
    const text = `${el.getAttribute("aria-label") ?? ""} ${el.textContent ?? ""}`;
    return NAMES.find(([re]) => re.test(text))?.[1] ?? text;
  });
}

afterEach(() => {
  cleanup();
  pushHealth = "healthy";
  setAuthLockout(null);
  clearErrors();
  vi.useRealTimers();
});

const page = () => (
  <>
    <button>Composer</button>
    <ErrorCount />
    <BannerStack />
    <ErrorAnnouncer />
  </>
);
const line = () => screen.queryByTestId("error-line")?.textContent ?? null;
const count = () => screen.queryByTestId("error-count")?.textContent ?? null;

describe("BannerStack", () => {
  it("shows one connection or update banner, most urgent first, and push only while connected", () => {
    // (connection, dashboard updated, update available, sandbox image, push unhealthy, banners top to bottom)
    const cases: [ConnectionBannerState | null, boolean, boolean, boolean, boolean, string[]][] = [
      [null, false, false, false, false, []],
      [null, false, true, false, true, ["update available", "push"]],
      // The sandbox image banner waits behind the AoE update, as in the TUI.
      [null, false, true, true, false, ["update available"]],
      [null, false, false, true, true, ["sandbox image", "push"]],
      ["down", true, true, true, true, ["disconnected"]],
      ["reconnected", false, true, false, true, ["reconnected", "push"]],
      ["reconnected", true, true, false, false, ["reconnected"]],
      [null, true, true, true, true, ["dashboard updated", "push"]],
    ];
    for (const [connection, dashboard, update, sandbox, pushUnhealthy, want] of cases) {
      forced = { connection, dashboard, update, sandbox };
      pushHealth = pushUnhealthy ? "revoked" : "healthy";
      const { container, unmount } = render(<BannerStack />);
      expect(shown(container), JSON.stringify({ connection, dashboard, update, sandbox, pushUnhealthy })).toEqual(want);
      unmount();
    }
  });

  it("shows Out of date below Disconnected and server settings and above the rest, and Restarting while a restart runs", () => {
    const cases: [Partial<NonNullable<typeof forced>>, boolean, string[]][] = [
      [{ connection: null, update: true, sandbox: true }, false, ["out of date"]],
      [{ connection: null, dashboard: true, update: true }, false, ["out of date"]],
      [{ connection: "reconnected", update: true }, false, ["reconnected"]],
      [{ connection: null }, true, ["server settings"]],
      [{ connection: "down" }, false, ["disconnected"]],
      [{ connection: "down", restartRequested: true }, false, ["restarting"]],
    ];
    for (const [overrides, serverSettings, want] of cases) {
      forced = { connection: null, dashboard: false, update: false, sandbox: false, replaced: true, ...overrides };
      const { container, unmount } = render(
        <BannerStack onRetryServerSettings={serverSettings ? () => {} : undefined} />,
      );
      expect(shown(container), JSON.stringify({ overrides, serverSettings })).toEqual(want);
      unmount();
    }
  });

  it("shows an auth lockout message instead of the Daemon-down banner", () => {
    forced = { connection: "down", dashboard: false, update: false, sandbox: false };
    setAuthLockout({ message: "Too many failed attempts. Try again in 900 seconds.", retryAfterSecs: 900 });
    const { container } = render(<BannerStack />);
    expect(shown(container)).toEqual(["auth lockout"]);
  });

  it("shows an error above the quieter banners for 10 visible seconds, then only its number", () => {
    vi.useFakeTimers();
    forced = { connection: "down", dashboard: false, update: true, sandbox: false };
    const { rerender } = render(page());
    act(() => addError("Failed to stop session"));
    act(() => void vi.advanceTimersByTime(60_000));
    expect([line(), count()]).toEqual([null, "1"]);

    forced = { ...forced, connection: null };
    rerender(page());
    act(() => void vi.advanceTimersByTime(9_000));
    expect([line(), count()]).toEqual(["Failed to stop session", null]);
    expect(screen.queryByText(/Update available/)).toBeNull();
    act(() => void vi.advanceTimersByTime(1_000));
    expect([line(), count()]).toEqual([null, "1"]);
    expect(screen.getByText(/Update available/)).toBeTruthy();
  });

  it("drops the network errors that led to the Disconnected bar and keeps the rest", () => {
    forced = { connection: null, dashboard: false, update: false, sandbox: false };
    render(page());
    act(() => {
      addError("Network error contacting /api/projects. Check your connection.");
      addError("Network error in the nightly build", { label: "Open", run: () => {} });
      addError("Failed to stop session");
      addError("Failed to stop session");
      setServerDown(true);
    });
    fireEvent.click(screen.getByRole("button", { name: "Show 2 errors" }));
    const rows = screen.getAllByRole("listitem").map((row) => row.textContent);
    expect(rows).toEqual([
      expect.stringMatching(/^Failed to stop session.*×2$/),
      expect.stringMatching(/^Network error in the nightly build/),
    ]);
    // Each button says which error it is for, as its own name is the same in every row.
    expect(
      screen.getAllByRole("button", { name: "Dismiss error", description: "Failed to stop session" }),
    ).toHaveLength(1);
    expect(
      screen.getByRole("button", { name: "Open", description: "Network error in the nightly build" }),
    ).toBeTruthy();
    expect(screen.getByRole("button", { name: "2 errors", expanded: true })).toBeTruthy();
    act(() => setServerDown(false));
  });

  it("offers to open a session only while another one is open, and keeps two of the same name apart", () => {
    forced = { connection: null, dashboard: false, update: false, sandbox: false };
    render(page());
    const open = (sessionId: string) => ({ label: "Open session", run: vi.fn(), sessionId });
    const buttons = () => screen.queryAllByRole("button", { name: "Open session" }).length;
    act(() => {
      setErrorsSession("a");
      addError("Message to “Docs” failed", open("a"));
      addError("Message to “Docs” failed", open("b"));
      setErrorsOpen(true);
    });
    expect([line(), buttons()]).toEqual([expect.stringContaining("2 errors"), 1]);
    act(() => setErrorsSession("c"));
    expect(buttons()).toBe(2);
    act(() => dismissSessionErrors("a"));
    expect(buttons()).toBe(1);
  });

  it("leaves an error from before an outage as the number, and shows one that came during it", () => {
    forced = { connection: null, dashboard: false, update: false, sandbox: false };
    render(page());
    act(() => {
      addError("Failed to stop session");
      setServerDown(true);
      setServerDown(false);
    });
    expect([line(), count()]).toEqual([null, "1"]);
    act(() => {
      setServerDown(true);
      addError("Session was not created");
      setServerDown(false);
    });
    expect(line()).toContain("Session was not created");
    // Dismissing the newer one in the list leaves the older one as the number.
    fireEvent.click(screen.getByRole("button", { name: "2 errors" }));
    fireEvent.click(screen.getByRole("button", { name: "Dismiss error", description: "Session was not created" }));
    act(() => setErrorsOpen(false));
    expect([line(), count()]).toEqual([null, "1"]);
  });

  it("lifts the line over a sheet that opens, and reads the page again only for a change that holds a dim", async () => {
    forced = { connection: null, dashboard: false, update: false, sandbox: false };
    const { container } = render(page());
    const sheet = document.createElement("div");
    sheet.className = "invisible";
    sheet.innerHTML = '<div class="page-dim"></div>';
    document.body.append(sheet);
    act(() => addError("Failed to stop session"));
    const lifted = () => !container.contains(screen.getByTestId("error-line"));
    expect(lifted()).toBe(false);

    const composer = screen.getByRole("button", { name: "Composer" });
    const reads = vi.spyOn(document, "querySelectorAll");
    await act(async () => {
      composer.className = "busy";
      composer.append(document.createElement("span"), "text");
    });
    expect(reads).not.toHaveBeenCalled();
    reads.mockRestore();

    await act(async () => void (sheet.className = ""));
    expect(lifted()).toBe(true);
    await act(async () => sheet.remove());
    expect(lifted()).toBe(false);

    // The terminal's Compose sheet dims only the pane under the header, so the line stays in its slot.
    render(
      <TerminalComposeSheet
        readOnly={false}
        drafts={shellComposeDrafts("compose")}
        title="api"
        bottomInset={0}
        onSubmit={() => true}
        notSentReason="Not sent."
        canSend
        onClose={() => {}}
      />,
    );
    await act(async () => {});
    expect(lifted()).toBe(false);
  });

  it("moves the open list under the line once it replaces the number", () => {
    forced = { connection: "down", dashboard: false, update: false, sandbox: false };
    vi.spyOn(HTMLElement.prototype, "getBoundingClientRect").mockImplementation(function (this: HTMLElement) {
      return { bottom: this.closest("[data-testid=error-line]") ? 88 : 40 } as DOMRect;
    });
    const { rerender } = render(page());
    act(() => addError("Failed to stop session"));
    fireEvent.click(screen.getByTestId("error-count"));
    expect(screen.getByTestId("error-list").style.top).toBe("50px");
    forced = { ...forced, connection: null };
    rerender(page());
    expect(screen.getByTestId("error-list").style.top).toBe("98px");
    vi.restoreAllMocks();
  });

  it("hands focus on as the line, the number and the list go, and reads each error out once", async () => {
    forced = { connection: null, dashboard: false, update: false, sandbox: false };
    const { rerender } = render(page());
    const composer = screen.getByRole("button", { name: "Composer" });
    const focused = () => document.activeElement;
    composer.focus();
    act(() => {
      addError("First");
      addError("Second");
    });
    expect(screen.getByTestId("error-announcer").textContent).toBe("Second");
    act(() => screen.getByRole("button", { name: "Dismiss error" }).focus());
    fireEvent.click(focused()!);
    // Closing it must not read "First" out again.
    expect(screen.getByTestId("error-announcer").textContent).toBe("");
    await vi.waitFor(() => expect(focused()).toBe(screen.getByTestId("error-count")));

    fireEvent.click(focused()!);
    expect(focused()).toBe(screen.getByRole("dialog", { name: "Errors" }));
    fireEvent.click(screen.getByRole("button", { name: "Clear all" }));
    await vi.waitFor(() => expect(focused()).toBe(composer));

    // A connection bar takes the line away from under the keyboard.
    act(() => addError("Third"));
    act(() => screen.getByRole("button", { name: "Dismiss error" }).focus());
    forced = { ...forced, connection: "down" };
    rerender(page());
    await vi.waitFor(() => expect(focused()).toBe(screen.getByTestId("error-count")));
  });
});
