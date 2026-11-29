// @vitest-environment jsdom

import { useState, type ComponentType } from "react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { lazyView } from "../../../lib/lazyView";
import { useFocusTrap } from "../../../hooks/useFocusTrap";
import { WizardLoading } from "../WizardLoading";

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

/** Mirrors App: the opener is captured above the lazy boundary and shared by the fallback and the wizard. */
function setup() {
  let release!: () => void;
  let fail!: () => void;
  const loaded = new Promise<void>((resolve, reject) => {
    release = resolve;
    fail = () => reject(new Error("chunk"));
  });
  const Lazy = lazyView<WizardProps>(
    () => loaded.then(() => StubWizard as ComponentType<WizardProps>),
    (p) => <WizardLoading onClose={p.onClose} opener={p.opener ?? null} />,
    (p) => <WizardLoading failed onClose={p.onClose} opener={p.opener ?? null} />,
  );
  function Host({ onClose }: { onClose: () => void }) {
    const [opener] = useState(() => document.activeElement as HTMLElement | null);
    return <Lazy onClose={onClose} opener={opener} />;
  }
  const opener = document.createElement("button");
  document.body.append(opener);
  opener.focus();
  return { opener, release, fail, Host };
}

describe("WizardLoading", () => {
  afterEach(() => {
    cleanup();
    document.body.innerHTML = "";
  });

  it("traps Tab while loading, hands focus to the wizard on load, and restores the opener on dismissal", async () => {
    const { opener, release, Host } = setup();
    const onClose = vi.fn();
    const view = render(<Host onClose={onClose} />);

    expect(screen.getByRole("dialog").getAttribute("aria-modal")).toBe("true");
    expect(document.activeElement).toBe(screen.getByRole("button", { name: "Close" }));
    expect(fireEvent.keyDown(document.activeElement!, { key: "Tab" })).toBe(false);

    await act(async () => release());
    expect(await screen.findByLabelText("Search projects")).toBe(document.activeElement);

    fireEvent.click(screen.getByRole("button", { name: "Done" }));
    view.unmount();
    expect(document.activeElement).toBe(opener);
  });

  it("returns focus to the opener when cancelled before the chunk loads", () => {
    const { opener, Host } = setup();
    const onClose = vi.fn();
    const view = render(<Host onClose={onClose} />);

    fireEvent.click(screen.getByRole("button", { name: "Close" }));
    expect(onClose).toHaveBeenCalledOnce();
    view.unmount();
    expect(document.activeElement).toBe(opener);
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
