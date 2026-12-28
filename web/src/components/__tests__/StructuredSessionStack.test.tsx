// @vitest-environment jsdom

import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { useEffect } from "react";
import { afterEach, describe, expect, it } from "vitest";
import { act, cleanup, render, screen, waitFor } from "@testing-library/react";
import { StructuredSessionStack } from "../StructuredSessionStack";
import { BACKDROP } from "../../lib/surfaces";
import { makeSession as baseSession } from "./fixtures";

afterEach(cleanup);

const makeSession = (id: string) => baseSession({ id, title: id, view: "structured" });
const sessions = ["s1", "s2", "s3"].map(makeSession);

function setup(initial: { id: string; persistent: boolean; limit: number }) {
  const mounts: Record<string, number> = {};
  const live = new Set<string>();
  let maxLive = 0;
  const Probe = ({ id, active }: { id: string; active: boolean }) => {
    useEffect(() => {
      mounts[id] = (mounts[id] ?? 0) + 1;
      live.add(id);
      maxLive = Math.max(maxLive, live.size);
      return () => void live.delete(id);
    }, [id]);
    return <div data-testid={`view-${id}`} data-active={String(active)} />;
  };
  const ui = (p: typeof initial) => (
    <StructuredSessionStack
      activeSessionId={p.id}
      sessions={sessions}
      persistent={p.persistent}
      maxPersistentViews={p.limit}
      renderSession={(session, active) => <Probe id={session.id} active={active} />}
    />
  );
  const { rerender } = render(ui(initial));
  return {
    mounts,
    maxLive: () => maxLive,
    // Lets the previous active session reach the recent list before the next switch.
    show: async (p: typeof initial) => {
      await act(async () => {});
      rerender(ui(p));
    },
  };
}

describe("StructuredSessionStack", () => {
  it("keeps recent sessions mounted, hidden and inert, and revisits without remounting", async () => {
    const { show, mounts } = setup({ id: "s1", persistent: true, limit: 3 });
    await show({ id: "s2", persistent: true, limit: 3 });
    await waitFor(() => expect(screen.getByTestId("view-s1")).toBeDefined());

    const hidden = screen.getByTestId("view-s1").parentElement!;
    expect(hidden.getAttribute("aria-hidden")).toBe("true");
    expect(hidden.hasAttribute("inert")).toBe(true);
    expect(screen.getByTestId("view-s1").dataset.active).toBe("false");

    await show({ id: "s1", persistent: true, limit: 3 });
    await waitFor(() => expect(screen.getByTestId("view-s1").dataset.active).toBe("true"));
    expect(mounts).toEqual({ s1: 1, s2: 1 });
  });

  it("darkens the strip behind an iPhone's clock for a dialog in the session on screen only", async () => {
    const css = readFileSync(resolve(import.meta.dirname, "../../index.css"), "utf8");
    const dims = css.match(/html:has\((\.page-dim:not.+)\) #top-edge \{/)?.[1] ?? "";
    expect(dims, "index.css has no `html:has(.page-dim:not(...)) #top-edge {` rule on one line").not.toBe("");
    const ui = (id: string) => (
      <StructuredSessionStack
        activeSessionId={id}
        sessions={sessions}
        persistent
        renderSession={({ id }) => id === "s1" && <div data-testid="dialog" className={BACKDROP} />}
      />
    );
    const { rerender } = render(ui("s1"));
    expect(document.querySelector(dims)).toBe(screen.getByTestId("dialog"));
    await act(async () => {});
    rerender(ui("s2"));
    expect(screen.getByTestId("dialog"), "its session stays mounted").toBeDefined();
    expect(document.querySelector(dims)).toBeNull();
  });

  it("never mounts more than the limit, evicting the least recent", async () => {
    const { show, maxLive } = setup({ id: "s1", persistent: true, limit: 2 });
    await show({ id: "s2", persistent: true, limit: 2 });
    await waitFor(() => expect(screen.getByTestId("view-s1")).toBeDefined());
    await show({ id: "s3", persistent: true, limit: 2 });

    await waitFor(() => expect(screen.queryByTestId("view-s1")).toBeNull());
    expect(screen.getByTestId("view-s2").dataset.active).toBe("false");
    expect(screen.getByTestId("view-s3").dataset.active).toBe("true");
    expect(maxLive()).toBe(2);
  });
});
