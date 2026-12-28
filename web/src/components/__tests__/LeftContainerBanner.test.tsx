// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, expect, it } from "vitest";
import { LeftContainerBanner } from "../LeftContainerBanner";

afterEach(() => {
  cleanup();
  window.localStorage.clear();
});

it("stays dismissed for a container, and shows for the next one left behind", () => {
  const at = (address: string) => <LeftContainerBanner session={{ id: "s1", left_container: `left at ${address}` }} />;
  const { unmount } = render(at("tcp://old"));
  fireEvent.click(screen.getByRole("button", { name: /dismiss/i }));
  expect(screen.queryByRole("status")).toBeNull();
  unmount();
  const again = render(at("tcp://old"));
  expect(screen.queryByRole("status")).toBeNull();
  again.rerender(at("tcp://older"));
  expect(screen.getByRole("status").textContent).toBe("left at tcp://older");
});
