// @vitest-environment jsdom

import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { act, cleanup, renderHook, waitFor } from "@testing-library/react";
import { loginStatus, logout } from "../../lib/api";
import { LOGIN_REQUIRED_EVENT, TOKEN_EXPIRED_EVENT } from "../../lib/fetchInterceptor";
import { clearErrors } from "../../lib/errorLog";
import { clearAcpCache } from "../useAcpSession";
import { dispatchThemePickerChanged } from "../useResolvedTheme";
import { useAuthGate } from "../app/useAuthGate";

vi.mock("../../lib/api", () => ({ loginStatus: vi.fn(), logout: vi.fn() }));
vi.mock("../../lib/errorLog", () => ({ clearErrors: vi.fn() }));
vi.mock("../../lib/phoneApp", () => ({ usePhoneAppPageState: vi.fn() }));
vi.mock("../useAcpSession", () => ({ clearAcpCache: vi.fn() }));
vi.mock("../useResolvedTheme", () => ({ dispatchThemePickerChanged: vi.fn() }));

const login = { required: true, authenticated: true, elevated: false, elevated_until_secs: null };

beforeEach(() => vi.resetAllMocks());
afterEach(cleanup);

it.each([
  [false, false, 1],
  [true, true, 1],
  [true, false, 0],
])("boot required=%s authenticated=%s only reads settings past the gate", async (required, authenticated, reads) => {
  vi.mocked(loginStatus).mockResolvedValue({ ...login, required, authenticated });
  const refresh = vi.fn(async () => {});
  const { result } = renderHook(() => useAuthGate(refresh));
  await waitFor(() => expect(result.current.loginRequired).toBe(required));
  expect(result.current.loginAuthenticated).toBe(authenticated);
  expect(refresh).toHaveBeenCalledTimes(reads);
});

it("a login-required event takes precedence over expired token entry, then login reloads settings and theme", async () => {
  vi.mocked(loginStatus).mockResolvedValue(login);
  const refresh = vi.fn(async () => {});
  const { result } = renderHook(() => useAuthGate(refresh));
  await waitFor(() => expect(result.current.loginRequired).toBe(true));
  act(() => void window.dispatchEvent(new Event(TOKEN_EXPIRED_EVENT)));
  expect(result.current.tokenExpired).toBe(true);
  act(() => void window.dispatchEvent(new Event(LOGIN_REQUIRED_EVENT)));
  expect(result.current.tokenExpired).toBe(false);
  expect(result.current.loginAuthenticated).toBe(false);
  act(() => result.current.handleLoginSuccess());
  expect(result.current.signedOut).toBe(false);
  expect(clearErrors).toHaveBeenCalled();
  expect(refresh).toHaveBeenCalledTimes(2);
  expect(dispatchThemePickerChanged).toHaveBeenCalledOnce();
});

it("a token accepted with login still required does not read settings; sign-out clears user data after its request", async () => {
  vi.mocked(loginStatus).mockResolvedValue({ ...login, authenticated: false });
  const refresh = vi.fn(async () => {});
  const { result } = renderHook(() => useAuthGate(refresh));
  await waitFor(() => expect(result.current.loginRequired).toBe(true));
  await act(async () => result.current.handleTokenSuccess());
  expect(result.current.signedOut).toBe(true);
  expect(refresh).not.toHaveBeenCalled();
  act(() => result.current.handleLoginSuccess());
  expect(result.current.loginAuthenticated).toBe(true);
  const pending = Promise.withResolvers<void>();
  vi.mocked(logout).mockReturnValue(pending.promise);
  let signingOut!: Promise<void>;
  act(() => {
    signingOut = result.current.handleLogout();
  });
  expect(clearAcpCache).not.toHaveBeenCalled();
  await act(async () => {
    pending.resolve();
    await signingOut;
  });
  expect(clearAcpCache).toHaveBeenCalledOnce();
  expect(clearErrors).toHaveBeenCalledTimes(3);
  expect(result.current.loginAuthenticated).toBe(false);
});
