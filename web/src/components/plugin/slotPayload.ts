import {
  createContext,
  createElement,
  type CSSProperties,
  type Dispatch,
  type MouseEvent,
  type SetStateAction,
} from "react";

import type { LucideIcon } from "lucide-react";

import { isAllowedHref, isInternalHref, navigateInternalHref } from "../../lib/pluginHref";

export type Obj = Record<string, unknown>;

// Plugin strings are untrusted: only allowed hrefs (see isAllowedHref) ever become links.
export function safeHref(href: string | undefined): string | undefined {
  return href && isAllowedHref(href) ? href : undefined;
}

/** Anchor props for a `safeHref` result: an internal href navigates via the
 *  router on a plain click; anything else is a normal new-tab external link. */
export function pluginLinkProps(href: string) {
  const internal = isInternalHref(href);
  return {
    href,
    target: internal ? undefined : "_blank",
    rel: internal ? undefined : "noopener noreferrer",
    onClick: (e: MouseEvent<HTMLAnchorElement>) => {
      if (!internal || e.defaultPrevented || e.button !== 0 || e.metaKey || e.ctrlKey || e.shiftKey || e.altKey) {
        return;
      }
      e.preventDefault();
      navigateInternalHref(href);
    },
  };
}

export function isObject(v: unknown): v is Obj {
  return typeof v === "object" && v !== null && !Array.isArray(v);
}

export function str(obj: Obj, key: string): string | undefined {
  const v = obj[key];
  return typeof v === "string" ? v : undefined;
}

export function objectList(obj: Obj, key: string): Obj[] | undefined {
  const v = obj[key];
  return Array.isArray(v) ? v.filter(isObject) : undefined;
}

export function renderIcon(icon: LucideIcon | undefined, className: string, style?: CSSProperties) {
  return icon && createElement(icon, { className, style, "aria-hidden": true });
}

// Forwarded verbatim with the action; the host injects the authoritative session_id.
export function actionParams(block: Obj): Obj | undefined {
  return isObject(block.params) ? block.params : undefined;
}

const sortKeys = (_: string, value: unknown) =>
  isObject(value) ? Object.fromEntries(Object.entries(value).sort(([a], [b]) => (a < b ? -1 : 1))) : value;

/** What pressing a block does; undefined when it is no control. The Daemon sets `session_id` and `origin` itself. */
export function blockAction(block: Obj): string | undefined {
  const method = str(block, "method");
  const params = { ...actionParams(block), session_id: undefined, origin: undefined };
  return method ? JSON.stringify([method, params], sortKeys) : str(block, "href");
}

/** Keys siblings by what they do, so a control never turns into another item's, and the rest by their order within
 *  their kind, so a section keeps its fold when its title changes. Equal ones are counted. */
export function keyedBlocks(blocks: Obj[]): [string, Obj][] {
  const seen = new Map<string, number>();
  return blocks.map((block) => {
    const id = JSON.stringify([str(block, "kind"), blockAction(block)]);
    const nth = seen.get(id) ?? 0;
    seen.set(id, nth + 1);
    return [`${id}#${nth}`, block];
  });
}

/** The unfinished presses of a pane by session and action; `baseline` is the UI revision the answer returned. */
export type PanePresses = Record<string, { baseline?: number }>;

/** Held by the pane, so a press outlives its button when another session is shown. */
export const PanePressesContext = createContext<[PanePresses, Dispatch<SetStateAction<PanePresses>>]>([{}, () => {}]);
