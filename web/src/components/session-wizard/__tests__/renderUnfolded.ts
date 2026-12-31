import { fireEvent, render, screen } from "@testing-library/react";

let unfold = true;

/** Renders, then unfolds More options unless `keepFolded` ran, since most cases drive its rows. */
export const renderUnfolded = ((...args: Parameters<typeof render>) => {
  const result = render(...args);
  const toggle = screen.queryByTestId("wizard-more-options");
  if (unfold && toggle?.getAttribute("aria-expanded") === "false") fireEvent.click(toggle);
  return result;
}) as typeof render;

/** Later renders leave More options as the form opens it. */
export function keepFolded() {
  unfold = false;
}

/** Later renders unfold More options. */
export function unfoldOnRender() {
  unfold = true;
}
