// @vitest-environment jsdom

import { afterEach, describe, expect, it } from "vitest";
import { cleanup, render, screen } from "@testing-library/react";
import { WarningStrip } from "../panelParts";

afterEach(cleanup);

describe("WarningStrip", () => {
  // resolved.rs lifts status-warning-text to 4.5:1 on the strip's bg-status-warning/10 tint.
  it("sets its title and message in the warning text colour", () => {
    render(
      <WarningStrip title="Action did not complete." onDismiss={() => {}} testId="strip">
        Could not send prompt (500).
      </WarningStrip>,
    );
    expect(screen.getByTestId("strip").className.split(/\s+/)).toContain("text-status-warning-text");
  });
});
