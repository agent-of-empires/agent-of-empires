// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, expect, it } from "vitest";
import { LeftContainerBanner } from "../LeftContainerBanner";

afterEach(() => {
  cleanup();
  window.localStorage.clear();
});

it("stays dismissed until a start leaves a container behind again, also at the same address", () => {
  const at = (count: number) => (
    <LeftContainerBanner session={{ id: "s1", left_container: "left at tcp://old", left_container_count: count }} />
  );
  const { unmount } = render(at(1));
  fireEvent.click(screen.getByRole("button", { name: /dismiss/i }));
  expect(screen.queryByRole("status")).toBeNull();
  unmount();
  const again = render(at(1));
  expect(screen.queryByRole("status")).toBeNull();
  again.rerender(at(3));
  expect(screen.getByRole("status").textContent).toBe("left at tcp://old");
});
