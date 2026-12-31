// @vitest-environment jsdom

import { act, render } from "@testing-library/react";
import { useCallback, useLayoutEffect } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { useTranscriptScroll } from "./useTranscriptScroll";
import { clearAcpCache } from "../../hooks/acpSession/stateCache";
import { loadScrollState, saveScrollState } from "../../lib/acpScrollState";

class FakeResizeObserver {
  static instances: FakeResizeObserver[] = [];
  readonly targets = new Set<Element>();

  constructor(private readonly callback: ResizeObserverCallback) {
    FakeResizeObserver.instances.push(this);
  }

  observe(target: Element): void {
    this.targets.add(target);
  }

  disconnect(): void {}

  fire(): void {
    this.callback([], this as unknown as ResizeObserver);
  }
}

type Metrics = {
  clientHeight: number;
  scrollHeight: number;
  scrollTop: number;
  cardPageTop: number;
};

type HarnessProps = {
  metrics: Metrics;
  sessionId: string;
  folded: boolean;
  closed: boolean;
  streamed: boolean;
};

function box(top: number, bottom: number): DOMRect {
  return {
    x: 0,
    y: top,
    width: 400,
    height: bottom - top,
    top,
    right: 400,
    bottom,
    left: 0,
    toJSON: () => ({}),
  };
}

function Harness({ metrics, sessionId, folded, closed, streamed }: HarnessProps) {
  const { viewportRef, belowViewportRef, messagesContentRef, scrollToMessage } = useTranscriptScroll({
    sessionId,
    canLoadEarlierHistory: false,
    loadEarlierHistory: () => {},
    loadingEarlierHistory: false,
    composerCollapsed: false,
    promptSeq: 0,
    hasEverOpened: true,
    localInflight: false,
  });
  useLayoutEffect(() => {
    const node = viewportRef.current;
    if (!node) return;
    Object.defineProperties(node, {
      clientHeight: { configurable: true, get: () => metrics.clientHeight },
      scrollHeight: { configurable: true, get: () => metrics.scrollHeight },
      scrollTop: {
        configurable: true,
        get: () => metrics.scrollTop,
        set: (value: number) => {
          metrics.scrollTop = Math.max(0, Math.min(value, metrics.scrollHeight - metrics.clientHeight));
        },
      },
      scrollTo: {
        configurable: true,
        value: ({ top }: ScrollToOptions) => {
          node.scrollTop = top ?? 0;
        },
      },
    });
    node.getBoundingClientRect = () => box(100, 100 + metrics.clientHeight);
  }, [metrics, viewportRef]);
  const setCard = useCallback(
    (node: HTMLElement | null) => {
      if (!node) return;
      node.getBoundingClientRect = () => {
        const top = 100 + metrics.cardPageTop - metrics.scrollTop;
        return box(top, top + 20);
      };
    },
    [metrics],
  );

  const card = closed ? null : folded ? (
    <section ref={setCard} data-tool-id="tool-1">
      tool output
    </section>
  ) : (
    <article ref={setCard} data-tool-id="tool-1" data-message-id="near-the-end">
      tool output
    </article>
  );

  return (
    <div ref={viewportRef} data-testid="viewport">
      <div ref={messagesContentRef} data-testid="content">
        {card}
        {streamed && <p>Follow-up text</p>}
      </div>
      <div ref={belowViewportRef} />
      <button type="button" onClick={() => scrollToMessage("near-the-end")}>
        Go
      </button>
    </div>
  );
}

function contentObserver(content: Element): FakeResizeObserver {
  const observer = FakeResizeObserver.instances.find((instance) => instance.targets.has(content));
  if (!observer) throw new Error("content ResizeObserver was not installed");
  return observer;
}

beforeEach(() => {
  FakeResizeObserver.instances = [];
  vi.stubGlobal("ResizeObserver", FakeResizeObserver);
});

afterEach(() => {
  vi.unstubAllGlobals();
});

describe("useTranscriptScroll fold corrections", () => {
  it("preserves escape scrolling coalesced with the observer's bottom-following scroll", () => {
    const metrics: Metrics = { clientHeight: 100, scrollHeight: 1200, scrollTop: 1100, cardPageTop: 1150 };
    const sessionId = "streaming-reader-escape";
    saveScrollState(sessionId, { stuck: true, top: metrics.scrollTop });
    const view = render(
      <Harness metrics={metrics} sessionId={sessionId} folded={false} closed={false} streamed={false} />,
    );
    const viewport = view.getByTestId("viewport") as HTMLDivElement;
    const content = view.getByTestId("content");
    act(() => viewport.dispatchEvent(new Event("scroll")));

    metrics.scrollHeight = 1400;
    act(() => contentObserver(content).fire());
    expect(viewport.scrollTop).toBe(1300);
    act(() => {
      viewport.scrollTop -= 160;
      viewport.dispatchEvent(new Event("scroll"));
    });
    expect(viewport.scrollTop).toBe(1140);

    metrics.scrollHeight = 1600;
    act(() => contentObserver(content).fire());
    expect(viewport.scrollTop).toBe(1140);
  });
});

it("holds the reader's place when an image loads above it", () => {
  const metrics: Metrics = { clientHeight: 100, scrollHeight: 1200, scrollTop: 1100, cardPageTop: 590 };
  const harness = <Harness metrics={metrics} sessionId="image-above" folded={false} closed={false} streamed={false} />;
  const view = render(harness);
  const viewport = view.getByTestId("viewport") as HTMLDivElement;
  act(() => {
    viewport.scrollTop = 600;
    viewport.dispatchEvent(new Event("scroll"));
  });

  metrics.scrollHeight += 73;
  metrics.cardPageTop += 73;
  act(() => contentObserver(view.getByTestId("content")).fire());
  expect(viewport.scrollTop).toBe(673);
});

it("keeps the reader's place while an open file or a maximized dock hides the viewport", () => {
  const reading = { clientHeight: 100, scrollHeight: 1200, scrollTop: 240, cardPageTop: 1150 };
  const metrics: Metrics = { ...reading, scrollTop: 1100 };
  const sessionId = "covered-reader";
  const harness = (streamed: boolean) => (
    <Harness metrics={metrics} sessionId={sessionId} folded={false} closed={false} streamed={streamed} />
  );
  const view = render(harness(false));
  const viewport = view.getByTestId("viewport") as HTMLDivElement;
  const observer = contentObserver(view.getByTestId("content"));
  // Leaving the bottom saves 600, so a saved 240 can only come from the `pagehide` below.
  for (const top of [1100, 600, reading.scrollTop]) {
    act(() => {
      viewport.scrollTop = top;
      viewport.dispatchEvent(new Event("scroll"));
    });
  }

  // Without layout everything measures 0; the browser gives the scroll position back with the layout.
  Object.assign(metrics, { clientHeight: 0, scrollHeight: 0, scrollTop: 0 });
  view.rerender(harness(true));
  act(() => observer.fire());
  act(() => window.dispatchEvent(new Event("pagehide")));
  expect(loadScrollState(sessionId)).toMatchObject({ stuck: false, top: 240 });

  Object.assign(metrics, reading);
  act(() => observer.fire());
  expect(viewport.scrollTop).toBe(240);
});

it.each([
  ["a sign-out", undefined],
  ["its deletion", "cleared"],
])("doesn't store the place again when the view closes after %s, but does in a view opened later", (_, cleared) => {
  const metrics: Metrics = { clientHeight: 100, scrollHeight: 1200, scrollTop: 1100, cardPageTop: 1150 };
  const readAt = (top: number) => {
    const view = render(
      <Harness metrics={metrics} sessionId="cleared" folded={false} closed={false} streamed={false} />,
    );
    const viewport = view.getByTestId("viewport");
    act(() => {
      viewport.scrollTop = top;
      viewport.dispatchEvent(new Event("scroll"));
    });
    return view;
  };
  const open = readAt(600);
  expect(loadScrollState("cleared")).toMatchObject({ stuck: false });
  clearAcpCache(cleared);
  open.unmount();
  expect(loadScrollState("cleared")).toBeNull();

  readAt(300).unmount();
  expect(loadScrollState("cleared")).toMatchObject({ stuck: false, top: 300 });
});

it("keeps a phone's reader at a message they went to that is close to the end", () => {
  vi.stubGlobal("matchMedia", () => ({ matches: true }));
  vi.stubGlobal("CSS", { escape: (id: string) => id });
  const metrics: Metrics = { clientHeight: 100, scrollHeight: 1200, scrollTop: 1100, cardPageTop: 1098 };
  const view = render(<Harness metrics={metrics} sessionId="went" folded={false} closed={false} streamed={false} />);
  const viewport = view.getByTestId("viewport") as HTMLDivElement;
  const scrolled = () => act(() => viewport.dispatchEvent(new Event("scroll")));
  scrolled();
  // Their last swipe still counts as one.
  act(() => viewport.dispatchEvent(new Event("touchmove")));
  act(() => view.getByRole("button", { name: "Go" }).click());
  scrolled();
  for (const grown of [1205, 1400]) {
    metrics.scrollHeight = grown;
    act(() => contentObserver(view.getByTestId("content")).fire());
    expect(viewport.scrollTop).toBe(1090);
  }
});
