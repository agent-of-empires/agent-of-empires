// @vitest-environment jsdom
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import { AgentProfileProvider } from "../../lib/agentProfileContext";
import { profileFor } from "../../lib/__tests__/agentProfileFixtures";
import type { QueuedPrompt } from "../../lib/acpTypes";
import { QueuedPromptsStrip } from "./PromptStrips";
import type { QueuedReason } from "./queuedReason";

afterEach(() => {
  cleanup();
});

function mk(id: string, text: string): QueuedPrompt {
  return { id, text, queuedAt: "2026-05-21T00:00:00.000Z" };
}

const IDLE: QueuedReason = { label: "Queued", reason: null, action: "send", soloAction: "send" };

function renderWithProfile(
  toolKey: string,
  queued: QueuedPrompt[],
  opts: {
    onRemove?: (id: string) => void;
    onClear?: (ids: string[]) => void;
    onEdit?: (id: string, text: string) => Promise<boolean>;
    onSendNow?: (prompt: QueuedPrompt) => void;
    canSendNow?: boolean;
    onStartAndSend?: () => void;
    onStopTurn?: () => void;
    reason?: QueuedReason;
    agent?: string;
    blockedReason?: string;
  } = {},
) {
  const profile = profileFor(toolKey);
  const view = (rows: QueuedPrompt[]) => (
    <AgentProfileProvider profile={profile}>
      <QueuedPromptsStrip
        queued={rows}
        onRemove={opts.onRemove ?? (() => {})}
        onEdit={opts.onEdit ?? (() => Promise.resolve(true))}
        onClear={opts.onClear ?? (() => {})}
        onSendNow={opts.onSendNow ?? (() => {})}
        canSendNow={opts.canSendNow ?? true}
        onStartAndSend={opts.onStartAndSend}
        onStopTurn={opts.onStopTurn}
        reason={opts.reason ?? IDLE}
        soloAliases={[...profile.clear_aliases, ...profile.compact_aliases]}
        agent={opts.agent ?? "Claude Code"}
        blockedReason={opts.blockedReason}
      />
    </AgentProfileProvider>
  );
  const mounted = render(view(queued));
  return { ...mounted, setRows: (rows: QueuedPrompt[]) => mounted.rerender(view(rows)) };
}

describe("QueuedPromptsStrip", () => {
  it.each(["saved", "held before saving", "held during save"] as const)(
    "keeps the inline draft until the edit is settled (%s)",
    async (outcome) => {
      const reply = Promise.withResolvers<boolean>();
      const onEdit = vi.fn(() => reply.promise);
      const row = mk("reset", "/clear");
      const { setRows } = renderWithProfile("claude", [row], { onEdit });
      fireEvent.click(screen.getByRole("button", { name: row.text }));
      const editor = screen.getByRole<HTMLTextAreaElement>("textbox");
      fireEvent.change(editor, { target: { value: "replacement draft" } });

      if (outcome === "held before saving") setRows([{ ...row, held: true }]);
      fireEvent.keyDown(editor, { key: "Enter" });
      if (outcome === "held before saving") {
        fireEvent.blur(editor);
        expect(onEdit).not.toHaveBeenCalled();
      } else {
        expect(onEdit).toHaveBeenCalledExactlyOnceWith(row.id, "replacement draft");
        expect(screen.getByRole("textbox")).toBe(editor);
      }
      if (outcome === "held during save") setRows([{ ...row, held: true }]);
      await act(async () => reply.resolve(outcome === "saved"));
      if (outcome === "saved") {
        expect(screen.queryByRole("textbox")).toBeNull();
      } else {
        expect(screen.getByRole("textbox")).toBe(editor);
        expect(editor.value).toBe("replacement draft");
        expect(editor.readOnly).toBe(true);
      }
    },
  );

  it("identifies a paused row and offers sending only for the other row", () => {
    renderWithProfile("codex", [mk("a", "hello"), { ...mk("b", "later"), pending: true, clearPending: true }]);
    const header = screen.getByTestId("queued-strip-header");
    act(() => header.focus());
    expect(screen.getByRole("tooltip").textContent).toMatch(/remove them individually/i);
    const paused = screen.getByRole("button", { name: "later" }).closest("li")!;
    expect(paused.textContent).toMatch(/paused.*remove/i);
    expect(paused.querySelector('[data-testid="queued-send-now"]')).toBeNull();
    expect(screen.getAllByTestId("queued-send-now")).toHaveLength(1);
  });

  it("bounds expanded Clear when a full Daemon queue has a local backlog", () => {
    const saved = Array.from({ length: 100 }, (_, i) => mk(`saved-${i}`, "saved"));
    const waiting = Array.from({ length: 101 }, (_, i) => ({
      ...mk(`waiting-${i}`, "waiting"),
      pending: true,
      waiting: true,
    }));
    const rows = [...saved, ...waiting];
    const onClear = vi.fn();
    const { setRows } = renderWithProfile("claude", rows, { onClear });
    fireEvent.click(screen.getByText("Show 199 more"));
    fireEvent.click(screen.getByText("Clear first 200"));
    const first = rows.slice(0, 200);
    expect(onClear).toHaveBeenCalledExactlyOnceWith(first.map((q) => q.id));

    onClear.mockClear();
    setRows(first);
    fireEvent.click(screen.getByText("Clear all"));
    expect(onClear).toHaveBeenCalledExactlyOnceWith(first.map((q) => q.id));
  });

  // A message row and a solo command row side by side, as the Daemon would queue them.
  it.each<[string, QueuedReason["action"], QueuedReason["soloAction"], [string, string], [string, string]]>([
    [
      "idle",
      "send",
      "send",
      ["Send this queued message now", "send:go"],
      ["Send this queued message now", "send:/compact"],
    ],
    // A steerable turn takes the message now, but the command needs the turn stopped first.
    ["a steerable turn", "send", "stopAndRun", ["Send this queued message now", "send:go"], ["Stop and run", "stop"]],
    [
      "a turn that can't be steered",
      "stopAndSend",
      "stopAndRun",
      ["Stop and send", "send:go"],
      ["Stop and run", "stop"],
    ],
    ["a stopped Worker", "startAndSend", "startAndSend", ["Start and send", "start"], ["Start and send", "start"]],
  ])("during %s, rows offer %s and %s", (_label, action, soloAction, plain, solo) => {
    const calls: string[] = [];
    const buttons = renderWithProfile("claude", [mk("a", "go"), mk("b", "/compact")], {
      reason: { label: "Queued", reason: "why", action, soloAction },
      onSendNow: (p) => calls.push(`send:${p.text}`),
      onStartAndSend: () => calls.push("start"),
      onStopTurn: () => calls.push("stop"),
    }).getAllByTestId("queued-send-now");
    for (const [btn, [name, call]] of [
      [buttons[0], plain],
      [buttons[1], solo],
    ] as const) {
      expect(btn.getAttribute("aria-label") ?? btn.textContent).toBe(name);
      expect(btn.getAttribute("aria-disabled")).toBeNull();
      // Text labels read at a contrast-validated token; the unread hue stays on the row's outline.
      if (!btn.getAttribute("aria-label")) {
        expect(btn.className).toContain("text-text-primary");
        expect(btn.className).not.toContain("text-status-unread");
      }
      calls.length = 0;
      fireEvent.click(btn);
      expect(calls).toEqual([call]);
    }
  });

  it("blocks Start and send with the composer's reason while the container is gone", () => {
    const calls: string[] = [];
    const why = "Recreate the container to send messages.";
    const buttons = renderWithProfile("claude", [mk("a", "go"), mk("b", "/compact")], {
      reason: { label: "Queued", reason: "why", action: "startAndSend", soloAction: "startAndSend" },
      onStartAndSend: () => calls.push("start"),
      blockedReason: why,
    }).getAllByTestId("queued-send-now");
    for (const btn of buttons) {
      expect([btn.getAttribute("aria-disabled"), btn.getAttribute("aria-label")]).toEqual(["true", why]);
      fireEvent.click(btn);
    }
    expect(calls).toEqual([]);
  });

  it.each<[string, Partial<QueuedReason>, boolean, string | null]>([
    [
      "compacting",
      {
        reason: "sends after compacting",
        action: "disabled",
        disabledReason: "Waiting: this message sends after compacting",
      },
      true,
      "Waiting: this message sends after compacting",
    ],
    // A new Session can't send yet: the strip's reason explains the wait instead of a generic hint.
    [
      "a starting Session",
      { reason: "sends when Claude Code is ready" },
      false,
      "Waiting: this message sends when Claude Code is ready",
    ],
    ["no live connection", {}, false, "Send now needs this dashboard connected and the Agent running"],
    // A "held …" reason isn't a sentence after "this message", so the connection hint stands.
    [
      "a held rate limit",
      { reason: "held until you resume: auto-resume is off" },
      false,
      "Send now needs this dashboard connected and the Agent running",
    ],
    ["a free Agent", {}, true, null],
  ])("Send now during %s", (_label, over, canSendNow, waiting) => {
    const sent: QueuedPrompt[] = [];
    const reason = { ...IDLE, ...over, soloAction: over.action ?? IDLE.soloAction };
    const btn = renderWithProfile("claude", [mk("a", "go")], {
      reason,
      canSendNow,
      onSendNow: (p) => sent.push(p),
    }).getByTestId("queued-send-now");
    // `aria-disabled` keeps the button focusable, so its tooltip and name can say why.
    expect((btn as HTMLButtonElement).disabled).toBe(false);
    expect(btn.getAttribute("aria-disabled")).toBe(waiting ? "true" : null);
    expect(btn.getAttribute("aria-label")).toBe(waiting ?? "Send this queued message now");
    fireEvent.click(btn);
    expect(sent).toHaveLength(waiting ? 0 : 1);
  });

  it.each([
    ["an open composer", undefined],
    ["a blocked composer", "Recreate the container to send messages."],
  ])("offers a waiting row only edit and drop with %s", (_label, blockedReason) => {
    const edits: [string, string][] = [];
    const drops: string[] = [];
    const { queryByTestId } = renderWithProfile(
      "claude",
      [{ ...mk("w", "wait for it"), pending: true, waiting: true }],
      { blockedReason, onEdit: async (id, text) => edits.push([id, text]) > 0, onRemove: (id) => drops.push(id) },
    );
    expect(queryByTestId("queued-send-now")).toBeNull();

    fireEvent.click(screen.getByRole("button", { name: "wait for it" }));
    fireEvent.change(screen.getByRole("textbox"), { target: { value: "edited" } });
    fireEvent.click(screen.getByTitle("Save (Enter)"));
    expect(edits).toEqual([["w", "edited"]]);
    fireEvent.click(screen.getByTitle("Drop this queued message"));
    expect(drops).toEqual(["w"]);
  });
});
