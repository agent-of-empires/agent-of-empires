import type { Dictation } from "../../hooks/useDictation";
import { DictationControls, DictationNotices } from "../Dictation";

/** Takes the header while a page records, so the page can neither hide nor imitate it. */
export function PageListening({ title, dictation }: { title: string; dictation: Dictation }) {
  return (
    <div
      role="group"
      aria-label={`${title} is listening`}
      // The header leaves out its own title while this is there, as for a page's tabs.
      data-page-tabs=""
      className="flex min-w-0 flex-1 items-center gap-3 md:max-w-md"
    >
      <span className="max-w-48 shrink-0 truncate text-[13px] md:text-body font-medium text-text-primary max-md:hidden">
        {title} is listening
      </span>
      <DictationControls dictation={dictation} />
    </div>
  );
}

/** The form for a Speech server, over the page. What went wrong with a recording is the page's to show. */
export function PageSpeechSetup({ dictation }: { dictation: Dictation }) {
  return <DictationNotices dictation={{ ...dictation, problem: null }} />;
}
