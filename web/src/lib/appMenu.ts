import type { OverflowItem } from "../components/OverflowMenu";

export const DOCS_URL = "https://www.agent-of-empires.com/docs";

/** Opens the dialog that adds a device, from outside App. */
export const OPEN_ADD_DEVICE_EVENT = "aoe:open-add-device";

/** The app's own items, at the end of the header's ⋯ and in the phone session list's. */
export function appMenuItems(h: {
  onOpenHelp: () => void;
  onOpenTips: () => void;
  onOpenAbout: () => void;
  /** Omitted where the Daemon refuses to add a device. */
  onAddDevice?: () => void;
  onLogout: () => void;
  loginRequired: boolean;
}): OverflowItem[] {
  const items: OverflowItem[] = [
    { label: "Help", onClick: h.onOpenHelp, opensDialog: true },
    { label: "Docs", onClick: () => void window.open(DOCS_URL, "_blank", "noopener,noreferrer") },
    { label: "Tips", onClick: h.onOpenTips, opensDialog: true },
    { label: "About", onClick: h.onOpenAbout, opensDialog: true },
  ];
  if (h.onAddDevice) items.push({ label: "Add a device", onClick: h.onAddDevice, separated: true, opensDialog: true });
  if (h.loginRequired) items.push({ label: "Sign out", onClick: h.onLogout });
  return items;
}
