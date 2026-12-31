import { ChevronRight, TabletSmartphone } from "lucide-react";
import { phoneApp, usePhoneAppServerName } from "../../lib/phoneApp";
import { Initial } from "../ServerSwitcher";

/** In the phone app, the way to its own settings, and this server's name over the ones that are the server's. */
export function ThisApp({ wide }: { wide?: boolean }) {
  const server = usePhoneAppServerName();
  const open = phoneApp()?.openSettings;
  if (!open || !server) return null;
  if (wide) {
    return (
      <>
        <button
          type="button"
          onClick={() => open()}
          className="flex items-center gap-2 px-3 py-1.5 rounded-md text-body text-left cursor-pointer transition-colors text-text-secondary hover:text-text-primary hover:bg-surface-800/60"
        >
          <TabletSmartphone className="size-3.5" strokeWidth={2} aria-hidden />
          This app
        </button>
        <div className="flex items-center gap-2 px-3 pt-4 pb-3 text-body font-semibold text-text-primary">
          <Initial name={server} className="size-5 text-[11px]" />
          <span className="truncate">{server}</span>
        </div>
      </>
    );
  }
  return (
    <>
      <button
        type="button"
        onClick={() => open()}
        className="mb-5 w-full flex items-center gap-3 min-h-12 px-4 py-2.5 text-[16px] text-left text-text-primary cursor-pointer bg-surface-800 border border-surface-700/50 rounded-2xl shadow-md active:bg-surface-700/60"
      >
        <TabletSmartphone className="size-4" strokeWidth={1.75} aria-hidden />
        <span className="flex-1">
          <span className="block">This app</span>
          <span className="block text-[13px] text-text-secondary">Theme, speech</span>
        </span>
        <ChevronRight className="size-3.5 text-text-dim" strokeWidth={2} aria-hidden />
      </button>
      <div className="flex items-center gap-2.5 px-4 pb-4 text-[17px] font-semibold text-text-primary">
        <Initial name={server} className="size-7 text-[13px]" />
        <span className="truncate">{server}</span>
      </div>
    </>
  );
}
