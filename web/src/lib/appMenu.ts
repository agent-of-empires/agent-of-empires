import type { OverflowItem } from "../components/OverflowMenu";

export const DOCS_URL = "https://www.agent-of-empires.com/docs";

/** Opens the dialog that adds a device, from outside App. */
export const OPEN_ADD_DEVICE_EVENT = "aoe:open-add-device";

/** The app's own items, at the end of the header's ⋯ and in the phone session list's. */
export function appMenuItems(h: {
  onOpenHelp: () => void;
  onOpenLegend: () => void;
  onOpenTips: () => void;
  onOpenAbout: () => void;
  /** Omitted where the Daemon refuses to add a device. */
  onAddDevice?: () => void;
  onLogout: () => void;
  loginRequired: boolean;
}): OverflowItem[] {
  const items: OverflowItem[] = [
    { label: "Help", onClick: h.onOpenHelp },
    { label: "Docs", onClick: () => void window.open(DOCS_URL, "_blank", "noopener,noreferrer") },
    { label: "Symbol legend", onClick: h.onOpenLegend },
    { label: "Tips", onClick: h.onOpenTips },
    { label: "About", onClick: h.onOpenAbout },
  ];
  if (h.onAddDevice) items.push({ label: "Add a device", onClick: h.onAddDevice, separated: true });
  if (h.loginRequired) items.push({ label: "Sign out", onClick: h.onLogout });
  return items;
}
