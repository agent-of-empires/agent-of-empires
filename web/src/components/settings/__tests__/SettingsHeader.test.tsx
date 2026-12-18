// @vitest-environment jsdom

import { afterEach, describe, expect, it } from "vitest";
import { act, cleanup, render, screen } from "@testing-library/react";
import { SettingsHeader } from "../SettingsHeader";
import { setHeaderPageSlot } from "../../../lib/headerSlot";
import { pageBackRef } from "../../../lib/pageBackFocus";

afterEach(cleanup);

// The app header's Back and page slot, which a wide screen draws in place of the phone's header.
function Page({ wide }: { wide: boolean }) {
  return (
    <>
      {wide && (
        <header>
          <button ref={pageBackRef}>Back</button>
          <div ref={setHeaderPageSlot} />
        </header>
      )}
      <SettingsHeader
        onClose={() => {}}
        saving={false}
        saveError={null}
        schema={[]}
        sidebar={[]}
        schemaLoading={false}
        onSearchJump={() => {}}
        sectionLabel="Theme"
      />
      <input aria-label="elsewhere" />
    </>
  );
}

describe("SettingsHeader", () => {
  it.each([
    ["phone to wide", false, "button", "Back", true],
    ["wide to phone", true, "button", "Back", true],
    ["phone to wide, focus elsewhere", false, "textbox", "elsewhere", false],
  ])("keeps focus on the Back that closes Settings (%s)", (_, wide, role, name, follows) => {
    const { rerender } = render(<Page wide={wide} />);
    const before = screen.getByRole(role, { name });
    act(() => before.focus());
    rerender(<Page wide={!wide} />);
    expect(document.activeElement).toBe(follows ? screen.getByRole("button", { name: "Back" }) : before);
  });
});
