// @vitest-environment jsdom

import { afterEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { lazyView, withOpener } from "../../lib/lazyView";
import { useFocusTrap } from "../../hooks/useFocusTrap";
import { DialogLoading } from "../DialogLoading";

interface WizardProps {
  onClose: () => void;
  opener?: HTMLElement | null;
}

/** Stands in for SessionWizard: a trapped modal that focuses its own field and restores to `opener`. */
function StubWizard({ onClose, opener }: WizardProps) {
  useFocusTrap(() => document.querySelector<HTMLElement>('[data-testid="stub-wizard"]'), {
    restoreFocus: true,
    opener,
  });
  return (
    <div data-testid="stub-wizard" role="dialog" aria-modal="true">
      <input aria-label="Search projects" autoFocus />
      <button onClick={onClose}>Done</button>
    </div>
  );
}

/** Mirrors App: `withOpener` captures the opener above the lazy boundary, shared by the fallback and the dialog. */
function setup() {
  const loading = { id: "wizard-loading", title: "New session", noun: "wizard" };
  let fail!: () => void;
  const loaded = new Promise<void>((_resolve, reject) => {
    fail = () => reject(new Error("chunk"));
  });
  const Host = withOpener(
    lazyView<WizardProps>(
      () => loaded.then(() => StubWizard),
      (p) => <DialogLoading {...loading} onClose={p.onClose} opener={p.opener ?? null} />,
      (p) => <DialogLoading {...loading} failed onClose={p.onClose} opener={p.opener ?? null} />,
    ),
  );
  const opener = document.createElement("button");
  document.body.append(opener);
  opener.focus();
  return { opener, fail, Host };
}

describe("DialogLoading", () => {
  afterEach(() => {
    cleanup();
    document.body.innerHTML = "";
  });

  it("offers Close and Reload when the chunk fails, and Close restores the opener", async () => {
    vi.spyOn(console, "error").mockImplementation(() => {});
    const { opener, fail, Host } = setup();
    const onClose = vi.fn();
    const view = render(<Host onClose={onClose} />);

    await act(async () => fail());
    expect(await screen.findByText("Couldn't load the wizard.")).toBeTruthy();
    expect(screen.getByRole("button", { name: "Reload" })).toBeTruthy();

    fireEvent.click(screen.getByRole("button", { name: "Close" }));
    expect(onClose).toHaveBeenCalledOnce();
    view.unmount();
    expect(document.activeElement).toBe(opener);
  });
});
