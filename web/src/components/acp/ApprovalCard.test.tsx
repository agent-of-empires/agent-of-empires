// @vitest-environment jsdom
// The card is the only UI gate before a destructive tool runs, so hold semantics are pinned closely.

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import { ApprovalCard } from "./ApprovalCard";
import type { Approval, ApprovalOption } from "../../lib/acpTypes";

const connection = vi.hoisted(() => ({ down: false }));
vi.mock("../../lib/connectionState", () => ({
  useServerDown: () => connection.down,
  OFFLINE_TITLE: "Disconnected",
}));

// The primitive needs a message context; the plan modal's own wiring is under test.
vi.mock("./Markdown", async () => {
  const { useAcpFileRef } = await import("./AcpFileRefContext");
  return {
    // A "LINK" in the text stands in for an in-repo file link in the rendered plan.
    Markdown: ({ text }: { text: string }) => {
      const { onOpenFileRef } = useAcpFileRef();
      return (
        <div data-testid="plan-rendered">
          {text}
          {text.includes("LINK") && (
            <a href="#plan-file" onClick={() => onOpenFileRef?.({ path: "/repo/PLAN.md" })}>
              plan file
            </a>
          )}
        </div>
      );
    },
  };
});

function makeApproval(over: Partial<Approval> = {}, args: unknown = { command: "ls -al" }, name = "Bash"): Approval {
  return {
    nonce: "n-1",
    tool_call: {
      id: "t-1",
      name,
      kind: "execute",
      args_preview: typeof args === "string" ? args : JSON.stringify(args),
      started_at: "2026-05-21T00:00:00Z",
    },
    destructive: false,
    requested_at: "2026-05-21T00:00:00Z",
    ...over,
  };
}

function mount(approval: Approval, onResolve = vi.fn().mockResolvedValue(undefined)) {
  render(<ApprovalCard approval={approval} canDecide onResolve={onResolve} />);
  return onResolve;
}
const hold = (el: HTMLElement, ms: number, start: "mouseDown" | "touchStart" = "mouseDown") => {
  fireEvent[start](el);
  act(() => {
    vi.advanceTimersByTime(ms);
  });
};

afterEach(() => {
  cleanup();
  vi.useRealTimers();
  connection.down = false;
});

const flush = () => act(async () => {});
// jsdom drops `scaleX(0)`, so an unset transform reads as an empty fill.
const fill = (button: HTMLElement) =>
  Number(
    /scaleX\(([\d.]+)\)/.exec(button.querySelector<HTMLElement>('span[aria-hidden="true"]')!.style.transform)?.[1] ?? 0,
  );

describe("ApprovalCard decisions", () => {
  it.each([
    ["Allow", "Allow"],
    ["Always", "AllowAlways"],
    ["Deny", "Deny"],
  ])("benign %s resolves %s on a single tap", (button, decision) => {
    const onResolve = mount(makeApproval());
    fireEvent.click(screen.getByText(button));
    expect(onResolve).toHaveBeenCalledTimes(1);
    expect(onResolve).toHaveBeenCalledWith(decision, undefined);
  });

  it.each([
    ["Allow", "Allow"],
    ["Always", "AllowAlways"],
    ["Deny", "Deny"],
  ])("rolls back a rejected %s and permits retry", async (button, decision) => {
    const onResolve = mount(
      makeApproval(),
      vi.fn().mockRejectedValueOnce(new Error("failed request")).mockResolvedValueOnce(undefined),
    );
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: button }));
    });
    for (const name of ["Allow", "Always", "Deny"]) {
      expect((screen.getByRole("button", { name }) as HTMLButtonElement).disabled).toBe(false);
    }
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: button }));
    });
    expect(onResolve).toHaveBeenCalledTimes(2);
    expect(onResolve).toHaveBeenLastCalledWith(decision, undefined);
  });

  it("returns to a retryable state when onResolve rejects", async () => {
    const onResolve = mount(
      makeApproval(),
      vi.fn().mockRejectedValueOnce(new Error("500")).mockResolvedValue(undefined),
    );
    const allow = screen.getByRole("button", { name: "Allow" });
    fireEvent.click(allow);
    expect(allow).toHaveProperty("disabled", true);
    await flush();
    expect(screen.getByText(/Could not submit/i)).toBeTruthy();
    expect(allow).toHaveProperty("disabled", false);
    fireEvent.click(allow);
    expect(onResolve).toHaveBeenCalledTimes(2);
  });

  it.each([
    ["the trio", makeApproval(), ["Allow", "Always", "Deny"]],
    ["a destructive approval", makeApproval({ destructive: true }), ["Hold to allow", "Deny"]],
    [
      "an answer list",
      makeApproval({
        choice: true,
        options: [
          { option_id: "a", name: "Answer A", kind: "allow_once" },
          { option_id: "b", name: "Answer B", kind: "allow_once" },
        ],
      }),
      ["Answer A", "Answer B", "Dismiss"],
    ],
  ])("disables and dims %s while the server is down", (_label, approval, names) => {
    connection.down = true;
    const onResolve = mount(approval);
    for (const name of names) {
      const button = screen.getByRole("button", { name: new RegExp(name) });
      expect(button).toHaveProperty("disabled", true);
      expect(button.className).toContain("opacity-50");
      fireEvent.click(button);
    }
    expect(onResolve).not.toHaveBeenCalled();
  });

  describe("destructive", () => {
    beforeEach(() => {
      vi.useFakeTimers();
    });

    it("expands by default, drops Always, and only allows after a full hold", () => {
      const onResolve = mount(makeApproval({ destructive: true }));
      expect(screen.getByText("Destructive action")).toBeTruthy();
      expect(screen.getByText("command")).toBeTruthy();
      expect(screen.queryByText("Always")).toBeNull();
      const button = screen.getByText("Hold to allow");
      hold(button, 100);
      fireEvent.mouseUp(button);
      expect(onResolve).not.toHaveBeenCalled();
      hold(button, 800);
      expect(onResolve).toHaveBeenCalledExactlyOnceWith("Allow", undefined);
    });

    it("requires a new full hold after permission is withdrawn and regranted", () => {
      const approval = makeApproval({ destructive: true });
      const onResolve = vi.fn().mockResolvedValue(undefined);
      const { rerender } = render(<ApprovalCard approval={approval} canDecide onResolve={onResolve} />);
      const button = screen.getByRole("button", { name: "Hold to allow" }) as HTMLButtonElement;
      hold(button, 400);
      rerender(<ApprovalCard approval={approval} canDecide={false} onResolve={onResolve} />);
      expect(button.disabled).toBe(true);
      act(() => {
        vi.advanceTimersByTime(50);
      });
      rerender(<ApprovalCard approval={approval} canDecide onResolve={onResolve} />);
      expect(button.disabled).toBe(false);
      act(() => {
        vi.advanceTimersByTime(500);
      });
      expect(onResolve).not.toHaveBeenCalled();

      hold(button, 799);
      expect(onResolve).not.toHaveBeenCalled();
      act(() => {
        vi.advanceTimersByTime(1);
      });
      expect(onResolve).toHaveBeenCalledExactlyOnceWith("Allow", undefined);
    });

    it.each([" ", "Enter"])("allows from the keyboard after an 800ms %j hold, ignoring key repeat", (key) => {
      const onResolve = mount(makeApproval({ destructive: true }));
      const button = screen.getByRole("button", { name: /Hold to allow/ });
      fireEvent.keyDown(button, { key });
      act(() => {
        vi.advanceTimersByTime(400);
      });
      expect(fill(button)).toBeCloseTo(0.49, 1);
      fireEvent.keyUp(button, { key });
      expect(fill(button)).toBe(0);
      act(() => {
        vi.advanceTimersByTime(1000);
      });
      expect(onResolve).not.toHaveBeenCalled();

      fireEvent.keyDown(button, { key });
      act(() => {
        vi.advanceTimersByTime(400);
      });
      fireEvent.keyDown(button, { key, repeat: true });
      act(() => {
        vi.advanceTimersByTime(400);
      });
      expect(onResolve).toHaveBeenCalledExactlyOnceWith("Allow", undefined);
    });

    it.each([
      ["keyboard", "window blur"],
      ["mouse", "window blur"],
      ["keyboard", "page hidden"],
    ])("cancels a %s hold on %s, where the release never reaches the card", (input, end) => {
      const hidden = vi.spyOn(document, "hidden", "get").mockReturnValue(false);
      const onResolve = mount(makeApproval({ destructive: true }));
      const button = screen.getByRole("button", { name: /Hold to allow/ });
      if (input === "keyboard") fireEvent.keyDown(button, { key: " " });
      else fireEvent.mouseDown(button);
      act(() => {
        vi.advanceTimersByTime(400);
      });
      fireEvent(document, new Event("visibilitychange"));
      expect(fill(button)).toBeGreaterThan(0);
      if (end === "window blur") fireEvent.blur(window);
      else {
        hidden.mockReturnValue(true);
        fireEvent(document, new Event("visibilitychange"));
      }
      expect(fill(button)).toBe(0);
      act(() => {
        vi.advanceTimersByTime(1000);
      });
      expect(onResolve).not.toHaveBeenCalled();
      hidden.mockRestore();
    });
  });
});

describe("ApprovalCard option lists", () => {
  const options = (names: string[], kind: ApprovalOption["kind"], prefix: string) =>
    names.map((name, i) => ({ option_id: `${prefix}-${i}`, name, kind }));
  const question = (over: Partial<Approval> = {}) =>
    makeApproval(
      {
        choice: true,
        options: options(["Option Alpha", "Option Bravo", "Option Charlie"], "allow_once", "choice"),
        ...over,
      },
      { message: "Which plan?" },
      "Pi select",
    );

  it("renders the focused option's markdown preview", () => {
    mount(
      question({
        options: [
          {
            option_id: "a",
            name: "Option Alpha",
            kind: "allow_once",
            preview: "**alpha detail** ![pic](https://example.test/x.png)",
          },
          { option_id: "b", name: "Option Bravo", kind: "allow_once" },
        ],
      }),
    );
    expect(screen.queryByTestId("option-preview")).toBeNull();
    fireEvent.focus(screen.getByRole("button", { name: "Option Alpha" }));
    expect(screen.getByTestId("option-preview").querySelector("strong")?.textContent).toBe("alpha detail");
    expect(screen.getByTestId("option-preview").querySelector("img")).toBeNull();
    fireEvent.focus(screen.getByRole("button", { name: "Option Bravo" }));
    expect(screen.queryByTestId("option-preview")).toBeNull();
    fireEvent.focus(screen.getByRole("button", { name: "Option Alpha" }));
    fireEvent.focus(screen.getByRole("button", { name: "Dismiss" }));
    expect(screen.queryByTestId("option-preview")).toBeNull();
  });

  it("shows a reject option's preview on the Deny button of an allow/deny approval", () => {
    mount(
      makeApproval({
        options: [
          { option_id: "ok", name: "Allow", kind: "allow_once" },
          { option_id: "no", name: "Reject", kind: "reject_once", preview: "**why not**" },
        ],
      }),
    );
    expect(screen.queryByTestId("option-preview")).toBeNull();
    fireEvent.focus(screen.getByRole("button", { name: "Deny" }));
    expect(screen.getByTestId("option-preview").querySelector("strong")?.textContent).toBe("why not");
    fireEvent.focus(screen.getByRole("button", { name: "Allow" }));
    expect(screen.queryByTestId("option-preview")).toBeNull();
  });

  it("offers no Deny in the plan modal when the request has no reject option", () => {
    mount(makeApproval({ plan: "# Plan", options: [{ option_id: "ok", name: "Yes", kind: "allow_once" }] }));
    fireEvent.click(screen.getByRole("button", { name: "View plan" }));
    const dialog = screen.getByRole("dialog");
    expect(within(dialog).getByRole("button", { name: "Allow" })).toBeTruthy();
    expect(within(dialog).queryByRole("button", { name: "Deny" })).toBeNull();
  });

  it("labels the trio's preview toggles and shares one toggle when Allow and Always are the same option", () => {
    const opt = (option_id: string, kind: ApprovalOption["kind"]) => ({
      option_id,
      name: option_id,
      kind,
      preview: `${option_id} detail`,
    });
    mount(makeApproval({ options: [opt("ok", "allow_once"), opt("all", "allow_always"), opt("no", "reject_once")] }));
    expect(screen.getAllByRole("button", { name: /^Preview / }).map((b) => b.textContent)).toEqual([
      "Preview Allow",
      "Preview Always",
      "Preview Deny",
    ]);
    cleanup();
    mount(makeApproval({ nonce: "n-same", options: [opt("ok", "allow_once"), opt("no", "reject_once")] }));
    expect(screen.getAllByRole("button", { name: /^Preview / }).map((b) => b.textContent)).toEqual([
      "Preview Allow",
      "Preview Deny",
    ]);
  });

  it("pins an option's preview with a toggle that never submits", () => {
    const onResolve = mount(
      question({
        options: [
          { option_id: "a", name: "Option Alpha", kind: "allow_once", preview: "**alpha detail**" },
          { option_id: "b", name: "Option Bravo", kind: "allow_once", preview: "**bravo detail**" },
        ],
      }),
    );
    expect(screen.getAllByRole("button", { name: "Preview Option Alpha" })).toHaveLength(1);
    const toggle = screen.getByRole("button", { name: "Preview Option Alpha" });
    fireEvent.click(toggle);
    expect(toggle.getAttribute("aria-expanded")).toBe("true");
    expect(screen.getByTestId("option-preview").querySelector("strong")?.textContent).toBe("alpha detail");
    // Competing focus and hover keep the pinned preview.
    fireEvent.focus(screen.getByRole("button", { name: "Option Bravo" }));
    fireEvent.mouseEnter(screen.getByRole("button", { name: "Option Bravo" }));
    expect(screen.getByTestId("option-preview").querySelector("strong")?.textContent).toBe("alpha detail");
    // Unpinning hides the preview even though Bravo was hovered meanwhile; hover shows it again.
    fireEvent.click(toggle);
    expect(toggle.getAttribute("aria-expanded")).toBe("false");
    expect(screen.queryByTestId("option-preview")).toBeNull();
    fireEvent.mouseEnter(screen.getByRole("button", { name: "Option Bravo" }));
    expect(screen.getByTestId("option-preview").querySelector("strong")?.textContent).toBe("bravo detail");
    expect(onResolve).not.toHaveBeenCalled();
  });

  // A bare Deny would be mapped to the first reject-kind option and sent as an answer.
  it("dismisses by cancelling, while an explicitly picked reject option still answers", () => {
    // Each card is its own request: one nonce's state carries across a remount.
    const rejectList = (nonce: string) =>
      question({ nonce, options: options(["Stop here", "Stop and revert"], "reject_once", "no") });
    const dismissed = mount(rejectList("n-dismissed"));
    fireEvent.click(screen.getByText("Dismiss"));
    expect(dismissed).toHaveBeenCalledExactlyOnceWith("Cancelled", undefined);
    cleanup();
    const picked = mount(rejectList("n-picked"));
    fireEvent.click(screen.getByText("Stop and revert"));
    expect(picked).toHaveBeenCalledExactlyOnceWith("Allow", "no-1");
  });

  describe("destructive", () => {
    beforeEach(() => {
      vi.useFakeTimers();
    });
    const destructive = () =>
      mount(
        makeApproval(
          {
            destructive: true,
            choice: true,
            options: [
              { option_id: "wipe", name: "Delete everything", kind: "allow_once" },
              { option_id: "logs", name: "Delete only logs", kind: "allow_once" },
            ],
          },
          { command: "rm -rf ./build" },
        ),
      );
    const option = (name: string) => screen.getByRole("button", { name });

    // An orphaned timer would run the answer the user moved away from.
    it("cancels an abandoned hold when a second one starts, and a released hold submits nothing", () => {
      const onResolve = destructive();
      const wipe = option("Delete everything");
      hold(wipe, 700, "touchStart");
      fireEvent.touchCancel(wipe);
      act(() => {
        vi.advanceTimersByTime(2000);
      });
      expect(onResolve).not.toHaveBeenCalled();

      hold(wipe, 400, "touchStart");
      hold(option("Delete only logs"), 400, "touchStart");
      expect(onResolve).not.toHaveBeenCalled();
      act(() => {
        vi.advanceTimersByTime(400);
      });
      expect(onResolve).toHaveBeenCalledExactlyOnceWith("Allow", "logs");
    });

    it("answers from the keyboard with the held option, and an early release cancels", () => {
      const onResolve = destructive();
      const logs = option("Delete only logs");
      fireEvent.keyDown(logs, { key: " " });
      act(() => {
        vi.advanceTimersByTime(400);
      });
      expect(fill(logs)).toBeCloseTo(0.49, 1);
      fireEvent.keyUp(logs, { key: " " });
      act(() => {
        vi.advanceTimersByTime(1000);
      });
      expect(onResolve).not.toHaveBeenCalled();
      fireEvent.keyDown(logs, { key: "Enter" });
      act(() => {
        vi.advanceTimersByTime(800);
      });
      expect(onResolve).toHaveBeenCalledExactlyOnceWith("Allow", "logs");
    });
  });
});

describe("ApprovalCard destructive rollback retry", () => {
  it.each([false, true])("requires a fresh full hold after rollback (choice=%s)", async (choice) => {
    vi.useFakeTimers();
    const onResolve = vi.fn().mockRejectedValueOnce(new Error("failed request")).mockResolvedValueOnce(undefined);
    mount(
      makeApproval({
        destructive: true,
        ...(choice
          ? {
              choice: true,
              options: [{ option_id: "retry-option", name: "Run destructive action", kind: "allow_once" }],
            }
          : {}),
      }),
      onResolve,
    );
    const button = () => screen.getByRole("button", { name: choice ? "Run destructive action" : "Hold to allow" });
    await act(async () => {
      hold(button(), 800);
    });
    expect((button() as HTMLButtonElement).disabled).toBe(false);
    fireEvent.click(button());
    hold(button(), 400);
    fireEvent.mouseUp(button());
    act(() => {
      vi.advanceTimersByTime(1000);
    });
    expect(onResolve).toHaveBeenCalledTimes(1);
    await act(async () => {
      hold(button(), 800);
    });
    expect(onResolve).toHaveBeenCalledTimes(2);
    expect(onResolve).toHaveBeenLastCalledWith("Allow", choice ? "retry-option" : undefined);
  });
});

describe("ApprovalCard plan viewer", () => {
  const PLAN = "# Plan\n\nProse with no bullets";
  const withPlan = () => makeApproval({ plan: PLAN }, "{ truncated json", "Ready to code?");

  it("resolves from the modal footer with the card's decisions", () => {
    for (const [label, decision] of [
      ["Allow", "Allow"],
      ["Always", "AllowAlways"],
      ["Deny", "Deny"],
    ] as const) {
      const onResolve = mount({ ...withPlan(), nonce: `n-${label}` });
      fireEvent.click(screen.getByText("View plan"));
      fireEvent.click(within(screen.getByRole("dialog")).getByText(label));
      expect(onResolve).toHaveBeenCalledExactlyOnceWith(decision, undefined);
      cleanup();
    }
  });

  it("offers only the choices the request carries", () => {
    const k = (kind: ApprovalOption["kind"]): ApprovalOption => ({ option_id: kind, name: kind, kind });
    // An absent list is legacy (the trio, covered above); an explicit empty one offers nothing.
    for (const [kinds, offered] of [
      [[], []],
      [["reject_once"], ["Deny"]],
      [["allow_once"], ["Allow"]],
      [["allow_always"], ["Always"]],
      [
        ["allow_once", "allow_always"],
        ["Allow", "Always"],
      ],
    ] as const) {
      mount(makeApproval({ plan: PLAN, nonce: `n-${kinds.join()}`, options: kinds.map(k) }, "{}", "Ready to code?"));
      fireEvent.click(screen.getByText("View plan"));
      const dialog = screen.getByRole("dialog");
      for (const label of ["Allow", "Always", "Deny"]) {
        expect(within(dialog).queryByText(label) !== null, `${kinds.join()} ${label}`).toBe(
          (offered as readonly string[]).includes(label),
        );
      }
      cleanup();
    }
  });

  it("answers a choice approval with its option id from the modal", () => {
    const options: ApprovalOption[] = [
      { option_id: "a", name: "Plan A", kind: "allow_once" },
      { option_id: "b", name: "Plan B", kind: "allow_once" },
    ];
    for (const [label, decision, optionId] of [
      ["Plan B", "Allow", "b"],
      ["Dismiss", "Cancelled", undefined],
    ] as const) {
      const onResolve = mount(
        makeApproval({ plan: PLAN, choice: true, options, nonce: `n-${label}` }, "{}", "Ready to code?"),
      );
      fireEvent.click(screen.getByText("View plan"));
      const dialog = screen.getByRole("dialog");
      expect(within(dialog).queryByText("Deny")).toBeNull();
      fireEvent.click(within(dialog).getByText(label));
      expect(onResolve).toHaveBeenCalledExactlyOnceWith(decision, optionId);
      cleanup();
    }
  });
});
