// @vitest-environment jsdom

import { afterEach, expect, it } from "vitest";
import { cleanup, render, screen } from "@testing-library/react";
import { SegmentedRow } from "../WizardRows";

afterEach(cleanup);

it.each([
  // Without a note the row is as before: one line at md, and no option is described.
  ["a disabled option, no note", true, undefined, { a: null, b: null }, true],
  // A note that isn't about a disabled option describes neither.
  ["a note, no disabled option", false, "about the row", { a: null, b: null }, false],
  ["a note and a disabled option", true, "why A is off", { a: "why A is off", b: null }, false],
])("links only a disabled option to the note: %s", (_label, disabled, note, described, oneLine) => {
  render(
    <SegmentedRow
      label="Pick"
      testId="row"
      value="b"
      onChange={() => {}}
      summary="summary"
      note={note}
      options={[
        { value: "a", label: "A", name: "Option A", disabled },
        { value: "b", label: "B", name: "Option B" },
      ]}
    />,
  );
  const describedText = (name: string) => {
    const id = screen.getByRole("radio", { name }).getAttribute("aria-describedby");
    return id ? (document.getElementById(id)?.textContent ?? "") : null;
  };
  expect({ a: describedText("Option A"), b: describedText("Option B") }).toEqual(described);
  expect(screen.getByTestId("row").className.includes("md:flex-nowrap")).toBe(oneLine);
});
