import type { FormEvent, ReactNode } from "react";

/** The box a secret goes in. 16px on touch screens at any width, since iOS zooms a smaller focused field. */
export const LOCK_INPUT =
  "w-full px-3 py-2.5 bg-surface-900 border border-surface-700/60 rounded-lg text-text-primary text-sm pointer-coarse:text-[16px] placeholder:text-text-dim focus:outline-none focus:ring-2 focus:ring-brand-600 focus:border-transparent disabled:opacity-50 transition-colors";

/**
 * The card both sign-in screens share. iOS lays its keyboard over the page without resizing it, so on touch screens
 * the card starts at the top with the box and its button first: they clear the keyboard, and on iOS nothing moves when
 * it opens.
 */
export function LockScreen({
  note,
  htmlFor,
  label,
  field,
  error,
  loading,
  canSubmit,
  submitLabel,
  loadingLabel,
  onSubmit,
  children,
}: {
  note?: ReactNode;
  htmlFor: string;
  label: string;
  field: ReactNode;
  error: string | null;
  loading: boolean;
  canSubmit: boolean;
  submitLabel: string;
  loadingLabel: string;
  onSubmit: (e: FormEvent) => void;
  /** Other ways in, below the submit button. */
  children?: ReactNode;
}) {
  return (
    <div className="h-(--app-height) flex items-center justify-center bg-surface-900 p-4 safe-area-inset pointer-coarse:items-start pointer-coarse:overflow-y-auto">
      <div className="w-full max-w-sm phone-landscape:max-w-xl animate-slide-up pointer-coarse:py-2">
        <form
          onSubmit={onSubmit}
          className="bg-surface-800 border border-surface-700/40 rounded-xl p-8 pointer-coarse:flex pointer-coarse:flex-col pointer-coarse:p-4 phone-landscape:flex-row phone-landscape:flex-wrap phone-landscape:gap-x-3"
        >
          {/* Logo */}
          <div
            className={`flex items-center justify-center gap-2 ${note ? "mb-6" : "mb-8"} pointer-coarse:mb-3 phone-landscape:hidden`}
          >
            <img src="/icon-192.png" alt="" width="28" height="28" className="rounded-sm" />
            <span className="font-mono text-lg text-text-primary tracking-tight">aoe</span>
          </div>

          {note && (
            <p className="text-meta text-text-secondary mb-6 text-center leading-relaxed pointer-coarse:order-last pointer-coarse:mt-4 pointer-coarse:mb-0 phone-landscape:basis-full">
              {note}
            </p>
          )}

          <div className="mb-4 phone-landscape:mb-0 phone-landscape:flex-1">
            <label htmlFor={htmlFor} className="block text-xs md:text-meta text-text-muted mb-2 font-medium">
              {label}
            </label>
            {field}
          </div>

          {error && (
            <p className="text-status-error text-xs md:text-meta mb-4 phone-landscape:order-1 phone-landscape:mt-2 phone-landscape:mb-0 phone-landscape:basis-full">
              {error}
            </p>
          )}

          <button
            type="submit"
            disabled={loading || !canSubmit}
            className="w-full pointer-coarse:min-h-11 phone-landscape:w-36 phone-landscape:self-end py-2.5 bg-brand-600 hover:bg-brand-hover text-text-on-brand text-sm font-medium rounded-lg transition-colors disabled:opacity-50 disabled:cursor-not-allowed cursor-pointer flex items-center justify-center gap-2"
          >
            {loading ? (
              <>
                <svg className="animate-spin h-4 w-4" viewBox="0 0 24 24" fill="none">
                  <circle className="opacity-25" cx="12" cy="12" r="10" stroke="currentColor" strokeWidth="4" />
                  <path
                    className="opacity-75"
                    fill="currentColor"
                    d="M4 12a8 8 0 018-8V0C5.373 0 0 5.373 0 12h4zm2 5.291A7.962 7.962 0 014 12H0c0 3.042 1.135 5.824 3 7.938l3-2.647z"
                  />
                </svg>
                {loadingLabel}
              </>
            ) : (
              submitLabel
            )}
          </button>

          {children}
        </form>
      </div>
    </div>
  );
}
