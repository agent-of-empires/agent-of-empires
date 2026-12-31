// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { PromptBlockedNote } from "../PromptBlockedNote";

const updateSettings = vi.fn();
vi.mock("../../lib/api", () => ({ updateSettings: (...a: unknown[]) => updateSettings(...a) }));

afterEach(() => {
  cleanup();
  vi.clearAllMocks();
});

const LONG =
  "Claude Code is asking whether to trust this folder, so the prompt was not typed. Turn on `pre_trust_agent_folders` ...";

describe("PromptBlockedNote", () => {
  it("an untrusted folder: plain reason, Turn on pre-trust after a confirmation, then Try again", async () => {
    updateSettings.mockResolvedValue("committed");
    const onTryAgain = vi.fn();
    render(
      <PromptBlockedNote
        label="Prompt not sent"
        code="agent_folder_not_trusted"
        message={LONG}
        onTryAgain={onTryAgain}
      />,
    );
    expect(screen.getByRole("alert").textContent).toBe(
      "Prompt not sent: Claude Code is asking whether to trust this folder, so the prompt was not typed.",
    );
    fireEvent.click(screen.getByRole("button", { name: "Turn on pre-trust" }));
    expect(updateSettings).not.toHaveBeenCalled();
    expect(screen.getByText(/also runs the repo's own \.claude\/settings\.json hooks/)).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "Turn on" }));
    await waitFor(() => expect(updateSettings).toHaveBeenCalledWith({ session: { pre_trust_agent_folders: true } }));
    fireEvent.click(await screen.findByRole("button", { name: "Try again" }));
    expect(onTryAgain).toHaveBeenCalled();
  });

  it("Try again runs once while it is in flight, and focus follows each step", async () => {
    updateSettings.mockResolvedValue("committed");
    let finish!: () => void;
    const onTryAgain = vi.fn(() => new Promise<void>((r) => (finish = r)));
    render(
      <PromptBlockedNote
        label="Prompt not sent"
        code="agent_folder_not_trusted"
        message={LONG}
        onTryAgain={onTryAgain}
      />,
    );
    fireEvent.click(screen.getByRole("button", { name: "Turn on pre-trust" }));
    expect(document.activeElement).toBe(screen.getByRole("button", { name: "Turn on" }));
    fireEvent.click(screen.getByRole("button", { name: "Turn on" }));
    const again = await screen.findByRole("button", { name: "Try again" });
    expect(document.activeElement).toBe(again);
    fireEvent.click(again);
    fireEvent.click(again);
    expect(onTryAgain).toHaveBeenCalledTimes(1);
    finish();
    await waitFor(() =>
      expect((screen.getByRole("button", { name: "Try again" }) as HTMLButtonElement).disabled).toBe(false),
    );
  });

  it("a refused trust write: trust the folder in place, since a new Session would ask again (#7299)", () => {
    render(
      <PromptBlockedNote
        label="Prompt not sent"
        code="agent_folder_trust_refused"
        message={LONG}
        onTryAgain={vi.fn()}
        onCopyPrompt={vi.fn()}
      />,
    );
    expect(screen.getByText(/choose \u201cYes, I trust this folder\u201d, then paste the prompt/)).toBeTruthy();
    expect(screen.getAllByRole("button").map((b) => b.textContent)).toEqual(["Copy prompt"]);
  });

  it("read-only shows the reason without actions", () => {
    render(<PromptBlockedNote label="Prompt not sent" code="agent_folder_not_trusted" message={LONG} disabled />);
    expect(screen.queryByRole("button")).toBeNull();
  });
});
