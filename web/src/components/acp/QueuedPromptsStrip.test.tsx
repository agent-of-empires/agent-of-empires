// @vitest-environment jsdom
import { act, cleanup, fireEvent, render, screen, within } from "@testing-library/react";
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

  it("explains why a held prompt blocks the queue and offers to remove that row", () => {
    const onRemove = vi.fn();
    renderWithProfile("claude", [{ ...mk("held", "/clear"), held: true }, mk("after", "follow-up")], { onRemove });
    expect(screen.getByTestId("queued-strip-reason").textContent).toContain("Remove all held prompts to continue.");
    const held = screen.getByRole("button", { name: "/clear" }).closest("li")!;
    expect(within(held).getByText("Delivery unconfirmed").textContent).toBe("Delivery unconfirmed");
    expect((within(held).getByRole("button", { name: "/clear" }) as HTMLButtonElement).disabled).toBe(true);
    for (const send of screen.getAllByTestId("queued-send-now")) {
      expect(send.getAttribute("aria-disabled")).toBe("true");
    }
    fireEvent.click(within(held).getByTitle("Drop this queued message"));
    expect(onRemove).toHaveBeenCalledExactlyOnceWith("held");
  });

  it.each([
    [
      "a pointer",
      false,
      "Click a queued prompt to edit it, or press ↑ in an empty composer. Enter saves, Esc cancels.",
    ],
    ["a touch-only device", true, "Tap a queued prompt to edit it, then tap ✓ to save."],
  ])("says how to edit a queued prompt under the rows on %s", (_device, touchOnly, hint) => {
    const original = window.matchMedia;
    // Touch-only: a coarse pointer and no fine one, the composer's own test.
    window.matchMedia = ((media: string) => ({
      matches: touchOnly ? media === "(pointer: coarse)" : media === "(any-pointer: fine)",
      media,
      addEventListener: () => {},
      removeEventListener: () => {},
    })) as unknown as typeof window.matchMedia;
    try {
      renderWithProfile("claude", [mk("a", "hello")]);
      expect(screen.getByTestId("queued-strip-edit-hint").textContent).toBe(hint);
      // The tooltip stays for a pointer.
      expect(screen.getByRole("button", { name: "hello" }).getAttribute("title")).toBe("Click to edit");
    } finally {
      window.matchMedia = original;
    }
  });

  // jsdom has no layout, so this checks the box classes; the mocked spec measures the rendered box.
  it("gives every row control a box of at least 32px", () => {
    const box = (el: HTMLElement) => {
      const classes = el.className.split(/\s+/);
      return classes.includes("min-h-8") && classes.includes("min-w-8");
    };
    const reason = (action: QueuedReason["action"]): QueuedReason => ({
      label: "Queued",
      reason: "x",
      action,
      soloAction: action,
    });
    const cases: [string, Parameters<typeof renderWithProfile>[2]][] = [
      ["Send now", {}],
      ["Stop and send", { reason: reason("stopAndSend"), onStopTurn: () => {} }],
      ["Start and send", { reason: reason("startAndSend"), onStartAndSend: () => {} }],
      ["Send now, unavailable", { canSendNow: false }],
      ["Stop and send, unavailable", { reason: reason("stopAndSend"), onStopTurn: () => {}, canSendNow: false }],
      // A blocked row renders the unavailable control, whatever its action would be.
      [
        "any row while blocked (the unavailable control)",
        { reason: reason("startAndSend"), onStartAndSend: () => {}, blockedReason: "why" },
      ],
    ];
    for (const [label, opts] of cases) {
      renderWithProfile("claude", [mk("a", "hello")], opts);
      const drop = screen.getByTitle("Drop this queued message");
      expect([label, box(screen.getByTestId("queued-send-now")), box(drop)]).toEqual([label, true, true]);
      if (opts?.blockedReason)
        expect(screen.getByTestId("queued-send-now").textContent).not.toContain("Start and send");
      cleanup();
    }
    renderWithProfile("claude", [mk("a", "lorem ipsum ".repeat(20))]);
    fireEvent.click(screen.getByRole("button", { name: "Show full queued message" }));
    expect(box(screen.getByRole("button", { name: "Collapse queued message" }))).toBe(true);
    cleanup();
    renderWithProfile("claude", [mk("a", "lorem ipsum ".repeat(20))]);
    expect(box(screen.getByRole("button", { name: "Show full queued message" }))).toBe(true);
    cleanup();
    renderWithProfile("claude", [mk("a", "hello")]);
    fireEvent.click(screen.getByRole("button", { name: "hello" }));
    expect(box(screen.getByTitle("Save (Enter)"))).toBe(true);
  });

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

  it.each<[string, QueuedPrompt[], string]>([
    // The Daemon holds confirmed rows, so they send with no tab open.
    ["Daemon-held rows", [mk("a", "hello")], "Sends when Codex is free, even if you close this tab."],
    // An unconfirmed row lives only in this browser until it reaches the Daemon.
    [
      "a strip with a pending row",
      [mk("a", "hello"), { ...mk("b", "later"), pending: true }],
      "A message isn't sent yet. This browser sends it when you're back online or reopen this chat.",
    ],
    [
      "a strip with a waiting row",
      [mk("a", "hello"), { ...mk("b", "later"), pending: true, waiting: true }],
      "A message isn't sent yet. This browser sends it after your earlier message.",
    ],
    [
      "a strip with a held row and a waiting row",
      [
        { ...mk("a", "hello"), held: true },
        { ...mk("b", "later"), pending: true, waiting: true },
      ],
      "Delivery unconfirmed. Remove all held prompts to continue.",
    ],
  ])("explains %s in a tooltip that opens on keyboard focus", (_label, queued, tip) => {
    renderWithProfile("codex", queued, { agent: "Codex" });
    const header = screen.getByTestId("queued-strip-header");
    expect(header.hasAttribute("title")).toBe(false);
    expect(screen.queryByRole("tooltip")).toBeNull();
    act(() => header.focus());
    expect(document.activeElement).toBe(header);
    const tooltip = screen.getByRole("tooltip");
    expect(tooltip.textContent).toBe(tip);
    expect(tooltip.textContent).not.toMatch(/tab stays open|other devices|Three closed chats/);
  });

  it.each<[string, QueuedReason, string, string | null]>([
    [
      "a held queue names why",
      { label: "Queued", reason: "sends when Codex finishes", action: "stopAndSend", soloAction: "stopAndRun" },
      "Queued (1)",
      "· sends when Codex finishes",
    ],
    ["an idle queue has no reason", IDLE, "Queued (1)", null],
    // Offline with a row the Daemon never got: nothing has been sent yet.
    [
      "an offline pending row",
      { label: "Not sent", reason: "sends when this dashboard reconnects", action: "dropOnly", soloAction: "dropOnly" },
      "Not sent (1)",
      "· sends when this dashboard reconnects",
    ],
  ])("%s", (_label, reason, header, reasonText) => {
    const { getByTestId, queryByTestId } = renderWithProfile("claude", [mk("a", "hello")], { reason });
    const headerEl = getByTestId("queued-strip-header");
    expect(headerEl.textContent?.startsWith(header)).toBe(true);
    expect(queryByTestId("queued-strip-reason")?.textContent ?? null).toBe(reasonText);
    // The header reads at the validated subtle contrast, not the dimmer token.
    expect(headerEl.closest("div")?.outerHTML).not.toContain("text-text-dim");
  });

  // Two entries stay under the desktop collapse threshold, so both rows render.
  it.each([
    ["claude", ["first", "/clear"], 1],
    ["claude", ["/clear", "second"], 1],
    ["claude", ["first", "second"], 0],
    ["claude", ["first", "/clear --hard"], 1],
    // The drain runs a compact command on its own, like a clear.
    ["claude", ["first", "/compact"], 1],
    ["codex", ["first", "/new"], 1],
    // gemini has no clear aliases, so `/clear` text is not a boundary.
    ["gemini", ["first", "/clear"], 0],
  ])("%s queue %o renders %i solo-command dividers", (tool, texts, dividers) => {
    const { queryAllByTestId } = renderWithProfile(
      tool,
      texts.map((t, i) => mk(String(i), t)),
    );
    expect(queryAllByTestId("queued-solo-boundary")).toHaveLength(dividers);
  });

  it.each([
    [["only"], null],
    [["first", "second"], "Clear all"],
    [["first", "second", "third"], "Clear 2 shown"],
  ] as const)("shows the clear scope for %o", (texts, label) => {
    const { queryByRole } = renderWithProfile(
      "claude",
      texts.map((t, i) => mk(String(i), t)),
    );
    expect(queryByRole("button", { name: /^clear /i })?.textContent ?? null).toBe(label);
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

  it("hides the row action when the row can only be dropped", () => {
    const reason: QueuedReason = { label: "Not sent", reason: "x", action: "dropOnly", soloAction: "dropOnly" };
    expect(renderWithProfile("claude", [mk("a", "go")], { reason }).queryByTestId("queued-send-now")).toBeNull();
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

  it("renders a thumbnail for an image attachment and no strip for text-only rows", () => {
    const withImage: QueuedPrompt = {
      ...mk("img", "look at this"),
      attachments: [{ kind: "image", mimeType: "image/png", dataB64: "aA==", name: "shot.png" }],
    };
    const { getByTestId, getByAltText } = renderWithProfile("claude", [withImage]);
    expect(getByTestId("queued-attachments")).toBeTruthy();
    expect((getByAltText("shot.png") as HTMLImageElement).src).toContain("data:image/png;base64,aA==");
    cleanup();
    expect(renderWithProfile("claude", [mk("a", "plain text")]).queryByTestId("queued-attachments")).toBeNull();
  });

  it("clamps a long prompt, then bounds the expanded text in a scroll box with the toggle outside it", () => {
    const { getByTitle, getByRole } = renderWithProfile("claude", [mk("a", "lorem ipsum ".repeat(500))]);
    const textButton = getByTitle("Click to edit");
    expect(textButton.className).toContain("line-clamp-3");
    // `block` would override line-clamp's -webkit-box display and render the whole paste.
    expect(textButton.className.split(/\s+/)).not.toContain("block");

    fireEvent.click(getByRole("button", { name: "Show full queued message" }));
    expect(getByTitle("Click to edit").className).not.toContain("line-clamp-3");
    const box = getByTitle("Click to edit").parentElement as HTMLElement;
    expect(box.className).toContain("max-h-48");
    expect(box.className).toContain("overflow-y-auto");
    const collapseToggle = getByRole("button", { name: "Collapse queued message" });
    expect(collapseToggle.textContent).toBe("Show less");
    expect(box.contains(collapseToggle)).toBe(false);
  });
});
