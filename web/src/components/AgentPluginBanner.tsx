import { useEffect, useState } from "react";
import { Puzzle } from "lucide-react";
import { dismissAgentPluginNotice, fetchAgentPluginNotices, type AgentPluginNotice } from "../lib/api";
import { CopyCommand } from "./UpdateBanner";

/** Offers the plugin that will take over an agent the user runs, until dismissed. */
export function AgentPluginBanner({ hidden = false }: { hidden?: boolean }) {
  const [notices, setNotices] = useState<AgentPluginNotice[]>([]);
  // Kept apart, since a read already on its way may still list a dismissed one.
  const [dismissed, setDismissed] = useState<string[]>([]);

  // Read again when the user comes back, maybe from running the install command, and every minute as the TUI does.
  useEffect(() => {
    if (hidden) return;
    let live = true;
    const read = () => {
      if (document.visibilityState !== "visible") return;
      void fetchAgentPluginNotices().then((answer) => {
        if (live && answer) setNotices(answer);
      });
    };
    read();
    const timer = setInterval(read, 60_000);
    window.addEventListener("focus", read);
    document.addEventListener("visibilitychange", read);
    return () => {
      live = false;
      clearInterval(timer);
      window.removeEventListener("focus", read);
      document.removeEventListener("visibilitychange", read);
    };
  }, [hidden]);

  const notice = notices.find(({ plugin_id }) => !dismissed.includes(plugin_id));
  if (hidden || !notice) return null;

  return (
    <div
      role="region"
      aria-label={`${notice.agent} plugin`}
      className="relative grid grid-cols-[auto_minmax(0,1fr)] gap-x-2.5 border-b border-brand-500/30 bg-brand-500/10 py-2 pl-3 pr-11 text-[13px] md:text-body leading-[1.45] text-text-primary animate-fade-in"
    >
      <Puzzle className="mt-2 h-4 w-4 text-brand-300" aria-hidden="true" />
      <div className="flex flex-wrap items-center gap-x-2 gap-y-1">
        <span className="font-semibold">{notice.agent} support is moving to a plugin.</span>
        <span className="text-text-secondary">On the machine running AoE, run</span>
        <CopyCommand command={notice.install_command} />
      </div>
      <button
        type="button"
        aria-label={`Dismiss ${notice.agent} plugin notice`}
        onClick={() => {
          setDismissed((prev) => [...prev, notice.plugin_id]);
          void dismissAgentPluginNotice(notice.plugin_id);
        }}
        className="absolute right-1.5 top-1 inline-flex h-8 w-8 cursor-pointer items-center justify-center rounded-md text-base leading-none text-text-subtle hover:text-text-primary"
      >
        &times;
      </button>
    </div>
  );
}
