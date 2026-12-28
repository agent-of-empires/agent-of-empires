import { createContext, useContext } from "react";
import { focusHandoffRef } from "../lib/focusHandoff";
import { phonePageBack } from "../lib/pageBackFocus";
import type { SandboxImageBannerState } from "./useSandboxImageBanner";

export interface SandboxImageContextValue {
  banner: SandboxImageBannerState;
  /** A banner above the sandbox one in `BannerStack` is on screen, so the sandbox banner can't show. */
  higherBannerShown: boolean;
  setHigherBannerShown: (shown: boolean) => void;
}

export const SandboxImageContext = createContext<SandboxImageContextValue | null>(null);

/** Null outside `SandboxImageProvider`, so a component rendered on its own shows no sandbox state. */
export function useSandboxImage(): SandboxImageContextValue | null {
  return useContext(SandboxImageContext);
}

/** Ref for the banner's × and the top bar's pull chip, which replace each other. When neither can take the focus, the
 *  top bar's ⋯ does, or the page's own Back where a phone hides that bar. */
export const sandboxNoticeRef = focusHandoffRef(
  () => phonePageBack() ?? document.querySelector<HTMLElement>("[data-topbar-controls] > :last-child > button"),
);
