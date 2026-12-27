import { useEffect, useLayoutEffect, useRef, useState } from "react";
import { Puzzle } from "lucide-react";
import { dismissAgentPluginNotice, fetchAgentPluginNotices, type AgentPluginNotice } from "../lib/api";
import { canTakeFocusBack } from "../lib/editingFocus";
import { CopyCommand } from "./UpdateBanner";

const noticeKey = ({ plugin_id, tool }: AgentPluginNotice) => `${plugin_id}:${tool}`;

/** Offers the plugin that will take over an agent the user runs, until dismissed. */
export function AgentPluginBanner({ hidden = false }: { hidden?: boolean }) {
  const [notices, setNotices] = useState<AgentPluginNotice[]>([]);
  // Dismissals whose save is still on its way.
  const [dismissed, setDismissed] = useState<string[]>([]);
  const latest = useRef(0);

  // Read again when the user comes back, maybe from running the install command, and every minute as the TUI does.
  useEffect(() => {
    if (hidden) return;
    const read = () => {
      if (document.visibilityState !== "visible") return;
      const id = ++latest.current;
      void fetchAgentPluginNotices().then((answer) => {
        if (id === latest.current && answer) setNotices(answer);
      });
    };
    read();
    const timer = setInterval(read, 60_000);
    window.addEventListener("focus", read);
    document.addEventListener("visibilitychange", read);
    return () => {
      latest.current += 1;
      clearInterval(timer);
      window.removeEventListener("focus", read);
      document.removeEventListener("visibilitychange", read);
    };
  }, [hidden]);

  const notice = notices.find((other) => !dismissed.includes(noticeKey(other)));
  if (hidden || !notice) return null;

  const dismiss = async () => {
    const key = noticeKey(notice);
    setDismissed((prev) => [...prev, key]);
    const saved = await dismissAgentPluginNotice(notice.plugin_id, notice.tool);
    // A read already on its way may still list it.
    latest.current += 1;
    if (saved) setNotices((prev) => prev.filter((other) => noticeKey(other) !== key));
    setDismissed((prev) => prev.filter((other) => other !== key));
  };
  return <Notice notice={notice} onDismiss={() => void dismiss()} />;
}

function Notice({ notice, onDismiss }: { notice: AgentPluginNotice; onDismiss: () => void }) {
  const ref = useRef<HTMLDivElement>(null);
  const focusBefore = useRef<Element | null>(null);
  // Focus inside goes back where it came from when the notice goes away.
  useLayoutEffect(() => {
    const el = ref.current;
    return () => {
      const before = focusBefore.current;
      if (el?.contains(document.activeElement) && canTakeFocusBack(before)) before.focus({ preventScroll: true });
    };
  }, []);

  return (
    <div
      ref={ref}
      onFocus={(e) => {
        if (!e.currentTarget.contains(e.relatedTarget)) focusBefore.current = e.relatedTarget;
      }}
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
        onClick={onDismiss}
        className="absolute right-1.5 top-1 inline-flex h-8 w-8 cursor-pointer items-center justify-center rounded-md text-base leading-none text-text-subtle hover:text-text-primary"
      >
        &times;
      </button>
    </div>
  );
}
