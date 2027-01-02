// @vitest-environment jsdom

import { afterEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";

import { toastBus } from "../../lib/toastBus";
import { RecreateContainerDialog } from "../sidebar/RecreateContainerDialog";
import { PANE_SURFACES, jsonResponse, makeSession, makeWorkspace, openRowMenu } from "./fixtures";

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
  toastBus.handler = null;
});

describe("Recreate container", () => {
  it.each([
    ["recreates and closes", jsonResponse({}, 200), null],
    [
      "stays open on a refusal and says why",
      jsonResponse({ error: "lifecycle_busy", message: "Session is busy" }, 409),
      "Session is busy",
    ],
  ])("%s", async (_label, response, refusal) => {
    const fetchSpy = vi.fn<typeof fetch>(async (url) =>
      String(url).endsWith("/surfaces") ? jsonResponse(PANE_SURFACES) : response,
    );
    vi.stubGlobal("fetch", fetchSpy);
    const writes = () => fetchSpy.mock.calls.filter(([url]) => !String(url).endsWith("/surfaces"));
    const info = vi.fn();
    toastBus.handler = { error: vi.fn(), info, push: vi.fn(), openLink: vi.fn() };
    openRowMenu(makeWorkspace("w", [makeSession({ id: "s1", title: "boxed", is_sandboxed: true })]));
    fireEvent.click(screen.getByTestId("sidebar-context-menu-recreate-container"));

    const dialog = screen.getByRole("dialog", { name: "Recreate container" });
    expect(dialog.textContent).toContain(
      "Files outside the Working directory and the Sandbox's mounted folders are lost, including anything installed inside the container.",
    );
    expect(dialog.textContent).toContain("a running turn stops");
    expect(writes()).toHaveLength(0);

    fireEvent.click(screen.getByTestId("recreate-container-confirm"));
    await vi.waitFor(() => expect(writes()).toHaveLength(1));
    expect(writes()[0]![0]).toBe("/api/sessions/s1/recreate-container");
    expect(writes()[0]![1]?.method).toBe("POST");
    if (refusal) {
      expect((await screen.findByRole("alert")).textContent).toBe(`Recreate container: ${refusal}`);
      expect(screen.getByRole("dialog", { name: "Recreate container" })).toBeTruthy();
      expect(info).not.toHaveBeenCalled();
    } else {
      await vi.waitFor(() => expect(screen.queryByRole("dialog", { name: "Recreate container" })).toBeNull());
      expect(info).toHaveBeenCalledWith("Restarting boxed on a new container…");
    }
  });

  it.each([false, true])(
    "warns about a quiet timeout without claiming failure or retrying (closed: %s)",
    async (closed) => {
      vi.useFakeTimers();
      const fetchSpy = vi.fn<typeof fetch>(async (_url, init) => {
        if (init?.method === "POST") return new Promise<Response>(() => {});
        return new Response(null, { status: 404 });
      });
      vi.stubGlobal("fetch", fetchSpy);
      const error = vi.fn();
      const info = vi.fn();
      const onRecreated = vi.fn();
      const onClose = vi.fn();
      toastBus.handler = { error, info, push: vi.fn(), openLink: vi.fn() };
      const view = render(
        <RecreateContainerDialog
          sessionId="timeout"
          sessionTitle="boxed"
          onClose={onClose}
          onRecreated={onRecreated}
        />,
      );
      try {
        fireEvent.click(screen.getByTestId("recreate-container-confirm"));
        fireEvent.click(screen.getByTestId("recreate-container-confirm"));
        if (closed) view.unmount();
        await act(async () => vi.advanceTimersByTimeAsync(30 * 60 * 1000));
        const warning = closed ? error.mock.calls[0]?.[0] : screen.getByRole("alert").textContent;
        expect(warning).toContain(
          "The Recreate outcome is unknown. It may still be running. Inspect the Session before retrying.",
        );
        expect(warning).toContain("The server stopped reporting this request");
        expect(warning).not.toContain("Couldn't recreate");
        expect(fetchSpy.mock.calls.filter(([, init]) => init?.method === "POST")).toHaveLength(1);
        expect(info).not.toHaveBeenCalled();
        expect(onRecreated).not.toHaveBeenCalled();
        expect(onClose).not.toHaveBeenCalled();
        if (!closed) expect(screen.getByTestId("recreate-container-confirm").hasAttribute("disabled")).toBe(false);
      } finally {
        vi.useRealTimers();
      }
    },
  );

  it("closes once the image build starts, still reports a failure, and refuses a second recreate", async () => {
    let answer: (response: Response) => void = () => {};
    const fetchSpy = vi.fn<typeof fetch>(() => new Promise<Response>((resolve) => (answer = resolve)));
    vi.stubGlobal("fetch", fetchSpy);
    const error = vi.fn();
    toastBus.handler = { error, info: vi.fn(), push: vi.fn(), openLink: vi.fn() };
    const onClose = vi.fn();
    const dialog = (building: boolean) => (
      <RecreateContainerDialog sessionId="s1" sessionTitle="boxed" onClose={onClose} building={building} />
    );
    const first = render(dialog(false));
    fireEvent.click(screen.getByTestId("recreate-container-confirm"));
    await vi.waitFor(() => expect(fetchSpy).toHaveBeenCalledTimes(1));

    first.rerender(dialog(true));
    expect(onClose).toHaveBeenCalled();
    first.unmount();
    render(dialog(true));
    fireEvent.click(screen.getByTestId("recreate-container-confirm"));
    expect((await screen.findByRole("alert")).textContent).toBe(
      "This Session's container is already being recreated. Wait for it to finish.",
    );
    expect(fetchSpy).toHaveBeenCalledTimes(1);

    const refused = jsonResponse({ error: "start_failed", message: "build failed" }, 500);
    refused.headers.set("AoE-Error-Code", "start_failed");
    answer(refused);
    await vi.waitFor(() => expect(error).toHaveBeenCalledWith("Recreate boxed's container: build failed"));
  });
});
