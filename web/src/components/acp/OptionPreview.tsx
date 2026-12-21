import ReactMarkdown from "react-markdown";
import remarkGfm from "remark-gfm";
import { MARKDOWN_COMPONENTS } from "./ToolPayload";

/** An option's markdown preview. Raw HTML is dropped; links and images are inert. */
export function OptionPreview({ text }: { text: string }) {
  return (
    <div
      data-testid="option-preview"
      className="acp-markdown mt-1 max-h-64 overflow-auto break-words rounded-lg border border-surface-700/50 bg-surface-950 p-2 text-[11px] md:text-meta text-text-secondary"
    >
      <ReactMarkdown remarkPlugins={[remarkGfm]} components={MARKDOWN_COMPONENTS} skipHtml>
        {text}
      </ReactMarkdown>
    </div>
  );
}
