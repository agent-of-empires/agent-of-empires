import type { InstallHint } from "./platform";

/** One platform's notification steps, shared by the install banner and Settings › Notifications. */
export interface InstallSteps {
  /** The banner's text after "Get notifications on this device." For `push`, Settings › Notifications is its link. */
  banner: { path?: string; text: string };
  /** The steps Settings › Notifications lists; `push` has none, since its Enable button is the step. */
  settings: readonly string[];
}

export const INSTALL_STEPS: Record<InstallHint, InstallSteps> = {
  ios: {
    banner: { path: "Share › Add to Home Screen", text: "Open AoE, sign in, and turn them on in Settings." },
    settings: [
      "Tap Share › Add to Home Screen.",
      "Open AoE from your Home Screen and sign in.",
      "Come back here and tap Enable notifications.",
    ],
  },
  push: {
    banner: { text: "Turn them on in Settings › Notifications." },
    settings: [],
  },
  other: {
    banner: { text: "Install AoE from your browser's menu. Open AoE, sign in, and turn them on in Settings." },
    settings: [
      "Install AoE from your browser's menu.",
      "Open AoE and sign in.",
      "Come back here and tap Enable notifications.",
    ],
  },
};
