// @vitest-environment jsdom

import { afterEach, expect, it } from "vitest";

import { refocusNearbyWhenRemoved } from "./keyboardNav";

afterEach(() => document.body.replaceChildren());

const header = (id: string) =>
  `<div data-testid="sidebar-group-header"><button id="${id}" data-sidebar-nav-item aria-expanded="true" aria-controls="rows-${id}"></button></div>
   <div id="rows-${id}" data-sidebar-rows><a id="row-${id}" href="#" data-testid="sidebar-session-row" data-sidebar-nav-item></a></div>`;
const sunk = `<div data-testid="sidebar-sunk-section"><button id="toggle" data-sidebar-nav-item aria-expanded="true"></button>
  <div data-sidebar-rows><a id="row-sunk" href="#" data-testid="sidebar-session-row" data-sidebar-nav-item></a></div></div>`;

it.each([
  { name: "a surviving Group header", rest: header("b"), focused: "b" },
  {
    name: "the first live session row once no header is left",
    rest: `<a id="row-lone" href="#" data-testid="sidebar-session-row" data-sidebar-nav-item></a>`,
    focused: "row-lone",
  },
  { name: "nothing in Snoozed & archived", rest: "", focused: undefined },
])("archiving a Group's last session moves focus to $name", async ({ rest, focused }) => {
  document.body.innerHTML = `<nav role="navigation" aria-label="Sessions sidebar"><div id="emptied">${header("a")}</div>${rest}${sunk}</nav>`;
  const removed = document.getElementById("a") as HTMLElement;
  removed.focus();
  refocusNearbyWhenRemoved(removed);

  document.getElementById("emptied")?.remove();
  await new Promise<void>((resolve) => queueMicrotask(resolve));

  expect(document.activeElement?.id || undefined).toBe(focused);
});
