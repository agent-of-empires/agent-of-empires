// @vitest-environment jsdom

import { afterEach, describe, expect, it } from "vitest";

import { resampleToolAnchors, sampleToolAnchors, toolAnchorDelta } from "./toolAnchor";

const rect = (top: number, bottom: number) => ({ top, bottom }) as DOMRect;

function setup(cards: Record<string, [number, number]>) {
  const viewport = document.createElement("div");
  viewport.getBoundingClientRect = () => rect(100, 600);
  document.body.append(viewport);
  const add = (id: string, [top, bottom]: [number, number]) => {
    const el = document.createElement("div");
    el.dataset.toolId = id;
    el.getBoundingClientRect = () => rect(top, bottom);
    viewport.append(el);
    return el;
  };
  for (const [id, span] of Object.entries(cards)) add(id, span);
  return { viewport, add };
}

afterEach(() => {
  document.body.replaceChildren();
});

describe("tool anchors", () => {
  it("measures how far a remounted card moved, so scrolling by it holds the place", () => {
    const { viewport, add } = setup({ a: [150, 200] });
    const anchors = sampleToolAnchors(viewport);
    anchors[0]!.el.remove();
    add("a", [190, 240]);
    expect(toolAnchorDelta(viewport, anchors)).toBe(40);
  });

  it("resamples while every anchor is attached, and keeps pre-fold anchors once one was folded away", () => {
    const { viewport, add } = setup({ a: [150, 200] });
    const anchors = sampleToolAnchors(viewport);
    expect(resampleToolAnchors(viewport, anchors)).not.toBe(anchors);
    expect(resampleToolAnchors(viewport, [])).toHaveLength(1);

    // A scroll event lands in the frame the fold does, before the correction.
    anchors[0]!.el.remove();
    add("a", [190, 240]);
    const kept = resampleToolAnchors(viewport, anchors);
    expect(kept).toBe(anchors);
    expect(toolAnchorDelta(viewport, kept)).toBe(40);
  });
});
