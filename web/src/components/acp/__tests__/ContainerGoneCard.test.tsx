// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from "vitest";
import { cleanup, render, screen } from "@testing-library/react";

import { useReducer } from "react";

import { emptyAcpState, type AcpEvent } from "../../../lib/acpTypes";
import { reducer, type Action } from "../../../hooks/acpSession/reducer";
import type { RecreateContainerBlock } from "../../sidebar/sessionActionTargets";
import { ContainerGoneCard } from "../ContainerGoneCard";
import { isNewSessionStarting } from "../startupWait";
import { SessionBanners } from "../SessionBanners";

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
});

const GONE = "This Session's sandbox container is gone. Recreate it or start a new Session and container.";
const frame = (seq: number, event: AcpEvent): Action => ({ kind: "frame", frame: { session_id: "s1", seq, event } });

/** A started Session whose last startup error is `event`, with the banners and the card wired as StructuredView wires
 *  them. */
function renderFailed(
  event: AcpEvent,
  {
    canRestart = true,
    block = null as RecreateContainerBlock | null,
    onRestore = undefined as (() => Promise<boolean>) | undefined,
  } = {},
) {
  vi.stubGlobal(
    "fetch",
    vi.fn(async (url: string) => {
      return new Response(JSON.stringify(url.endsWith("/install-info") ? { display_name: "Claude" } : {}));
    }),
  );
  function Owner() {
    const [state, send] = useReducer(reducer, reducer(emptyAcpState(), frame(1, event)));
    const connection = {
      status: "open",
      hasEverOpened: true,
      reconnecting: false,
      retryCount: 0,
      maxRetries: 7,
    } as const;
    return (
      <>
        <SessionBanners
          sessionId="s1"
          state={state}
          startingAgent={isNewSessionStarting(state, connection, "absent", true) ? "Claude" : null}
          canRestart={canRestart}
          onRestarted={(epoch, retriedError) => send({ kind: "restart_started", epoch, retriedError })}
          acpWorkerState="absent"
          trashedAt={null}
          archivedAt={null}
          snoozedUntil={null}
          dismissError={vi.fn()}
          onSwitchToTerminal={vi.fn()}
          onRestore={onRestore}
        />
        {state.startupError && state.startupCause?.kind === "container_missing" && (
          <ContainerGoneCard
            sessionId="s1"
            message={state.startupError}
            canRestart={canRestart}
            recreateContainer={{ block, title: "my-session" }}
            newSession={{ project: "proj", open: vi.fn() }}
            onRestore={onRestore}
            onRecreated={() =>
              send({ kind: "restart_started", epoch: state.restartEpoch, retriedError: state.startupError ?? "" })
            }
          />
        )}
      </>
    );
  }
  render(<Owner />);
}

const GONE_LINE = "This Session's sandbox container is gone.";
const typed: AcpEvent = { AgentStartupError: { message: GONE, cause: { kind: "container_missing" } } };
const buttons = () => Array.from(screen.getByTestId("state-card").querySelectorAll("button"), (b) => b.textContent);

describe("ContainerGoneCard", () => {
  it("offers Recreate only where it's offered, and otherwise names the control that is", () => {
    const rows: [string, { canRestart?: boolean; block?: RecreateContainerBlock | null }, string, string[]][] = [
      ["normal", {}, "Recreate it to use this Session again.", ["Recreate container", "New Session in proj"]],
      // Read-only and CityHall dashboards, whatever the Session's state.
      ["read-only", { canRestart: false }, "Ask the owner to recreate the container.", []],
      ["read-only, trashed", { canRestart: false, block: "trashed" }, "Ask the owner to recreate the container.", []],
      [
        "archived",
        { block: "archived" },
        "Unarchive this Session from the sidebar, then recreate its container.",
        ["New Session in proj"],
      ],
      [
        "trashed",
        { block: "trashed" },
        "Restore this Session from Trash, then recreate its container.",
        ["Restore", "New Session in proj"],
      ],
      ["creating", { block: "creating" }, "Wait for this Session to finish being created.", ["New Session in proj"]],
      ["deleting", { block: "deleting" }, "Wait for this Session to finish being deleted.", ["New Session in proj"]],
    ];
    const got = rows.map(([name, opts]) => {
      renderFailed(typed, { ...opts, onRestore: vi.fn(async () => true) });
      const seen = [name, screen.getByTestId("container-gone-line").textContent, buttons()];
      cleanup();
      return seen;
    });
    expect(got).toEqual(rows.map(([name, , line, actions]) => [name, `${GONE_LINE} ${line}`, [...actions, "Details"]]));
  });
});
