// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";
import { LeftContainerBanner } from "../LeftContainerBanner";

const daemon = vi.hoisted(() => ({ state: {} as Record<string, string | null> }));
vi.mock("../../lib/api", () => ({
  getWebUiState: vi.fn(async () => ({ ...daemon.state })),
  patchWebUiState: vi.fn(async (patch: Record<string, string | null>) => !!Object.assign(daemon.state, patch)),
}));

afterEach(cleanup);

it("stays dismissed in every browser until a start leaves a container behind again", async () => {
  const at = (count: number) => (
    <LeftContainerBanner session={{ id: "s1", left_container: "left at tcp://old", left_container_count: count }} />
  );
  const { unmount } = render(at(1));
  fireEvent.click(await screen.findByRole("button", { name: /dismiss/i }));
  expect(screen.queryByRole("status")).toBeNull();
  await waitFor(() => expect(daemon.state).toEqual({ "left-container:s1": "1" }));
  unmount();

  // Another browser: only the Daemon knows. Leaving the same address again changes only the count.
  const again = render(at(3));
  expect((await screen.findByRole("status")).textContent).toBe("left at tcp://old");
  again.rerender(at(1));
  expect(screen.queryByRole("status")).toBeNull();
});
