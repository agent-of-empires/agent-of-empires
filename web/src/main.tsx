// Import order matters: logging, then token and code capture, then legacy URL redirect.
import "./logging-init";
import { StrictMode } from "react";
import { createRoot } from "react-dom/client";
import "./lib/token";
import "./lib/deviceCode";
import "./lib/legacySessionRedirect";
import { BrowserRouter } from "react-router-dom";
import App from "./App";
import { ErrorBoundary } from "./components/ErrorBoundary";
import { ToastBusBridge, ToastProvider } from "./components/Toasts";
import { installFetchErrorToasts } from "./lib/fetchInterceptor";
import { installFileEditGuards } from "./lib/fileEditGuard";
import { markIosStandalone } from "./lib/editingFocus";
import { recordStoredSessions } from "./hooks/useOrphanSweep";
import { warnOfStaleIosInstall } from "./lib/staleIosInstall";
import { fillCachedThemeFallbacks } from "./lib/theme";
import "./index.css";

if ("serviceWorker" in navigator) {
  navigator.serviceWorker.register("/sw.js");
}

installFetchErrorToasts();
markIosStandalone();
// Before App renders, so before the first session list is requested.
recordStoredSessions();
warnOfStaleIosInstall();
installFileEditGuards();
fillCachedThemeFallbacks();

createRoot(document.getElementById("root")!).render(
  <StrictMode>
    <ErrorBoundary>
      <ToastProvider>
        <ToastBusBridge />
        <BrowserRouter>
          <App />
        </BrowserRouter>
      </ToastProvider>
    </ErrorBoundary>
  </StrictMode>,
);
