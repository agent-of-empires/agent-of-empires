/** 36x20 switch from the Suggestions settings design. */
export function SuggestionSwitch({
  ref,
  checked,
  onChange,
  label,
  disabled,
}: {
  ref?: React.Ref<HTMLButtonElement>;
  checked: boolean;
  onChange: (v: boolean) => void;
  label: string;
  disabled?: boolean;
}) {
  return (
    <button
      ref={ref}
      type="button"
      role="switch"
      aria-checked={checked}
      aria-label={label}
      disabled={disabled}
      onClick={() => onChange(!checked)}
      className={`relative inline-flex h-5 w-9 shrink-0 items-center rounded-full transition-colors cursor-pointer disabled:cursor-not-allowed disabled:opacity-50 max-md:after:absolute max-md:after:-inset-3 ${
        checked ? "bg-brand-600" : "bg-surface-700"
      }`}
    >
      <span
        className={`inline-block h-4 w-4 rounded-full bg-white shadow-sm transition-transform ${
          checked ? "translate-x-[18px]" : "translate-x-0.5"
        }`}
      />
    </button>
  );
}
