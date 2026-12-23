// @vitest-environment jsdom
import { render, screen } from "@testing-library/react";
import { useLayoutEffect } from "react";
import { afterEach, expect, it } from "vitest";

import { setServerDown, useServerDown } from "../connectionState";

afterEach(() => setServerDown(false));

// A sibling's layout effect runs after the hook renders but before it subscribes, the window a change could slip through.
it("useServerDown sees the Daemon go down between its render and its subscription", () => {
  function Probe() {
    return <span>{useServerDown() ? "down" : "up"}</span>;
  }
  function GoDown() {
    useLayoutEffect(() => setServerDown(true), []);
    return null;
  }
  render(
    <>
      <Probe />
      <GoDown />
    </>,
  );
  expect(screen.getByText("down")).toBeTruthy();
});
