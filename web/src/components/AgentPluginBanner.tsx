import { useEffect, useState } from "react";
import { Puzzle } from "lucide-react";
import { dismissAgentPluginNotice, fetchAgentPluginNotices, type AgentPluginNotice } from "../lib/api";
import { CopyCommand } from "./UpdateBanner";

/** Offers the plugin that will take over an agent the user runs, until dismissed. */
export function AgentPluginBanner({ hidden = false }: { hidden?: boolean }) {
  // `null` until a read answers; an unreadable one is read again when the banner shows.
  const [notices, setNotices] = useState<AgentPluginNotice[] | null>(null);

  useEffect(() => {
    if (hidden || notices !== null) return;
    let live = true;
    void fetchAgentPluginNotices().then((answer) => {
      if (live && answer) setNotices(answer);
    });
    return () => {
      live = false;
    };
  }, [hidden, notices]);

  const notice = notices?.[0];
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
          setNotices((prev) => prev?.slice(1) ?? null);
          void dismissAgentPluginNotice(notice.plugin_id);
        }}
        className="absolute right-1.5 top-1 inline-flex h-8 w-8 cursor-pointer items-center justify-center rounded-md text-base leading-none text-text-subtle hover:text-text-primary"
      >
        &times;
      </button>
    </div>
  );
}
