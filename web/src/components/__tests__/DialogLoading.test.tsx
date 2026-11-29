// @vitest-environment jsdom

import { type ComponentType } from "react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { lazyView, withOpener } from "../../lib/lazyView";
import { useFocusTrap } from "../../hooks/useFocusTrap";
import { DialogLoading } from "../DialogLoading";
import { AboutModal } from "../AboutModal";
import { HelpOverlay } from "../HelpOverlay";

vi.mock("../../lib/api", () => ({ fetchAbout: vi.fn().mockResolvedValue(null) }));

interface WizardProps {
  onClose: () => void;
  opener?: HTMLElement | null;
  sessionId?: string | null;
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
function setup(
  View: ComponentType<WizardProps> = StubWizard,
  loading = { id: "wizard-loading", title: "New session", noun: "wizard" },
) {
  let release!: () => void;
  let fail!: () => void;
  const loaded = new Promise<void>((resolve, reject) => {
    release = resolve;
    fail = () => reject(new Error("chunk"));
  });
  const Host = withOpener(
    lazyView<WizardProps>(
      () => loaded.then(() => View),
      (p) => <DialogLoading {...loading} onClose={p.onClose} opener={p.opener ?? null} />,
      (p) => <DialogLoading {...loading} failed onClose={p.onClose} opener={p.opener ?? null} />,
    ),
  );
  const opener = document.createElement("button");
  document.body.append(opener);
  opener.focus();
  return { opener, release, fail, Host };
}

describe("DialogLoading", () => {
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

  it.each([
    ["help-overlay", HelpOverlay, { id: "help-loading", title: "Help", noun: "help overlay" }],
    ["about-modal", AboutModal, { id: "about-loading", title: "About", noun: "about dialog" }],
  ] as const)("%s: traps focus while loading, then restores the opener on close", async (loadedId, View, loading) => {
    const { opener, release, Host } = setup(View as ComponentType<WizardProps>, loading);
    const onClose = vi.fn();
    const view = render(<Host onClose={onClose} sessionId={null} />);

    expect(screen.getByTestId(loading.id)).toBeTruthy();
    expect(document.activeElement).toBe(screen.getByRole("button", { name: "Close" }));
    expect(fireEvent.keyDown(document.activeElement!, { key: "Tab" })).toBe(false);

    await act(async () => release());
    expect(await screen.findByTestId(loadedId)).toBeTruthy();
    expect(screen.queryByTestId(loading.id)).toBeNull();

    fireEvent.click(screen.getByRole("button", { name: "Close" }));
    expect(onClose).toHaveBeenCalledOnce();
    view.unmount();
    expect(document.activeElement).toBe(opener);
  });

  it.each([
    ["Help", { id: "help-loading", title: "Help", noun: "help overlay" }, "Couldn't load the help overlay."],
    ["About", { id: "about-loading", title: "About", noun: "about dialog" }, "Couldn't load the about dialog."],
  ] as const)(
    "%s: a failed chunk shows Close and Reload, and Close restores the opener",
    async (name, loading, copy) => {
      vi.spyOn(console, "error").mockImplementation(() => {});
      const { opener, fail, Host } = setup(StubWizard, loading);
      const onClose = vi.fn();
      const view = render(<Host onClose={onClose} />);

      await act(async () => fail());
      expect(await screen.findByText(copy)).toBeTruthy();
      expect(screen.getByRole("heading", { name })).toBeTruthy();
      expect(screen.getByRole("button", { name: "Reload" })).toBeTruthy();

      fireEvent.click(screen.getByRole("button", { name: "Close" }));
      expect(onClose).toHaveBeenCalledOnce();
      view.unmount();
      expect(document.activeElement).toBe(opener);
    },
  );
});
