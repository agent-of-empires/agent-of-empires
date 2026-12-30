import { lazy, Suspense, useState, type ComponentType, type JSX, type ReactNode } from "react";
import { ErrorBoundary } from "../components/ErrorBoundary";
import { reloadDocument } from "./sessionRoute";
import { BUTTON_INLINE } from "../lib/surfaces";

const loadFailed = (
  <div className="flex h-full flex-col items-center justify-center gap-3 bg-surface-900 text-text-secondary">
    <div className="text-meta uppercase tracking-wide">Couldn't load this view.</div>
    <button type="button" onClick={reloadDocument} className={BUTTON_INLINE}>
      Reload
    </button>
  </div>
);

/**
 * Code-split a view: renders `fallback` (given the view's props if a function) until `load` resolves, then the
 * component with the same props. `failed` replaces the default Reload panel when the import rejects.
 */
export function lazyView<P extends object>(
  load: () => Promise<ComponentType<P>>,
  fallback: ReactNode | ((props: P) => ReactNode),
  failed?: ReactNode | ((props: P) => ReactNode),
) {
  const Lazy = lazy(() => load().then((component) => ({ default: component })));
  return function LazyView(props: P) {
    return (
      <ErrorBoundary
        fallback={failed === undefined ? loadFailed : typeof failed === "function" ? failed(props) : failed}
      >
        <Suspense fallback={typeof fallback === "function" ? fallback(props) : fallback}>
          <Lazy {...(props as P & JSX.IntrinsicAttributes)} />
        </Suspense>
      </ErrorBoundary>
    );
  };
}

/** Captures the opener above the lazy boundary, so the loading modal and the loaded one restore focus to the same element. */
export function withOpener<P extends { opener?: HTMLElement | null }>(View: ComponentType<P>) {
  return function WithOpener(props: Omit<P, "opener">) {
    const [opener] = useState(() => document.activeElement as HTMLElement | null);
    return <View {...(props as P & JSX.IntrinsicAttributes)} opener={opener} />;
  };
}
