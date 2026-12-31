// @vitest-environment jsdom

import { describe, expect, it } from "vitest";
import { render } from "@testing-library/react";
import { HooksReadOnlyPanel } from "../HooksReadOnlyPanel";
import { buildEffectiveHooks } from "../../../lib/profileHooks";

describe("HooksReadOnlyPanel", () => {
  it("explains why hooks are read-only and exposes no controls", () => {
    const { container, getByText } = render(
      <HooksReadOnlyPanel groups={buildEffectiveHooks({ on_create: ["echo hi"] }, { on_launch: ["echo global"] })} />,
    );
    expect(getByText(/remote code execution/i)).toBeTruthy();
    expect(container.querySelectorAll("input, textarea, button, select")).toHaveLength(0);
  });
});
