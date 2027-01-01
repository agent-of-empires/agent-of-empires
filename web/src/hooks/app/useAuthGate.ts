// Which sign-in screen, if any, stands before the dashboard.

import { useCallback, useEffect, useState } from "react";
import { loginStatus, logout } from "../../lib/api";
import { scannedDeviceCode } from "../../lib/deviceCode";
import { clearErrors } from "../../lib/errorLog";
import { LOGIN_REQUIRED_EVENT, TOKEN_EXPIRED_EVENT, noteSignIn, resetTokenExpired } from "../../lib/fetchInterceptor";
import { usePhoneAppPageState } from "../../lib/phoneApp";
import { clearAcpCache } from "../useAcpSession";
import { dispatchThemePickerChanged } from "../useResolvedTheme";

export function useAuthGate(refreshAppSettings: () => Promise<void>) {
  const [loginRequired, setLoginRequired] = useState<boolean | null>(null);
  const [loginAuthenticated, setLoginAuthenticated] = useState(true);
  const [tokenExpired, setTokenExpired] = useState(false);
  /** Signing in with a one-time code; a null `code` asks for one. */
  const [deviceSignIn, setDeviceSignIn] = useState<{ code: string | null } | null>(
    scannedDeviceCode ? { code: scannedDeviceCode } : null,
  );

  useEffect(() => {
    const onTokenExpired = () => setTokenExpired(true);
    window.addEventListener(TOKEN_EXPIRED_EVENT, onTokenExpired);
    // Re-arm a 401 handled before this listener attached, so boot or resume cannot swallow it.
    resetTokenExpired();
    return () => window.removeEventListener(TOKEN_EXPIRED_EVENT, onTokenExpired);
  }, []);

  // Login refusal must replace token entry, which App otherwise shows first.
  useEffect(() => {
    const onLoginRequired = () => {
      setTokenExpired(false);
      setLoginRequired(true);
      setLoginAuthenticated(false);
    };
    window.addEventListener(LOGIN_REQUIRED_EVENT, onLoginRequired);
    return () => window.removeEventListener(LOGIN_REQUIRED_EVENT, onLoginRequired);
  }, []);

  // Protected settings cannot be read until sign-in succeeds.
  useEffect(() => {
    loginStatus().then(({ required, authenticated }) => {
      setLoginRequired(required);
      setLoginAuthenticated(authenticated);
      if (!required || authenticated) {
        void refreshAppSettings();
      }
    });
  }, [refreshAppSettings]);

  const signedOut = tokenExpired || (loginRequired && !loginAuthenticated);
  usePhoneAppPageState(!!signedOut);
  // Discard a scanned code after the Daemon confirms this browser is signed in.
  if (deviceSignIn && loginRequired && !signedOut) setDeviceSignIn(null);

  // The Daemon refuses both before a sign-in.
  const readSettingsAndTheme = () => {
    void refreshAppSettings();
    dispatchThemePickerChanged();
  };

  const handleTokenSuccess = () => {
    clearErrors();
    setTokenExpired(false);
    // Re-check login status now that token auth works
    loginStatus().then(({ required, authenticated }) => {
      setLoginRequired(required);
      setLoginAuthenticated(authenticated);
      if (!required || authenticated) readSettingsAndTheme();
    });
  };

  const handleLoginSuccess = () => {
    // A request still under way at sign-out, or an expired login, can have left errors of whoever was here before.
    clearErrors();
    setLoginAuthenticated(true);
    // Before the first read of the new login, so that its own rejection counts.
    noteSignIn();
    readSettingsAndTheme();
  };

  const handleDeviceSignIn = () => {
    setDeviceSignIn(null);
    // The new login needs no token.
    setTokenExpired(false);
    setLoginRequired(true);
    handleLoginSuccess();
  };

  const handleLogout = useCallback(async () => {
    await logout();
    clearAcpCache();
    clearErrors();
    setLoginAuthenticated(false);
  }, []);

  return {
    loginRequired,
    loginAuthenticated,
    tokenExpired,
    signedOut,
    deviceSignIn,
    setDeviceSignIn,
    handleTokenSuccess,
    handleLoginSuccess,
    handleDeviceSignIn,
    handleLogout,
  };
}
