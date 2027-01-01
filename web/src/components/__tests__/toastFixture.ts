import { vi } from "vitest";
import type { ToastApi } from "../../lib/toastBus";

export function makeToast(overrides: Partial<ToastApi> = {}): ToastApi {
  return {
    push: vi.fn(),
    info: vi.fn(),
    error: vi.fn(),
    action: vi.fn(),
    infoAction: vi.fn(() => vi.fn()),
    openLink: vi.fn(),
    ...overrides,
  };
}
