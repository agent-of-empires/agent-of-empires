import type { ReactNode } from "react";

import { DictationText } from "./Dictation";
import { MESSAGE_TEXT } from "./messageFieldClasses";

type Dictation = Parameters<typeof DictationText>[0]["dictation"];

/** A message field with the words being dictated drawn over it. */
export function MessageField({
  dictation,
  size,
  children,
}: {
  dictation: Dictation;
  size: string;
  children: ReactNode;
}) {
  return (
    <div className="relative flex flex-col">
      {children}
      <DictationText dictation={dictation} className={`${MESSAGE_TEXT} ${size}`} />
    </div>
  );
}
