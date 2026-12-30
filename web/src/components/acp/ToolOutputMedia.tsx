import type { ReactNode } from "react";
import { FileDown, Image as ImageIcon, Link as LinkIcon, Music } from "lucide-react";

import type { ToolOutputBlock } from "../../lib/acpTypes";
import { ExpandableImage } from "./artifactMedia";
import { CopyRow } from "./CopyRow";
import { SAFE_LINK_SCHEMES, SAFE_MEDIA_SCHEMES, safeUri } from "./ToolCardChrome";

/** Structured completion payload rendered under any tool card, or with `bare`
 *  inside a card body that already supplies the box. A block with no usable
 *  bytes or uri degrades to a labelled placeholder rather than vanishing. */
export function ToolOutputMedia({ blocks, bare }: { blocks: ToolOutputBlock[]; bare?: boolean }) {
  return (
    <div
      className={
        bare
          ? "space-y-2 border-t border-surface-800 px-3 py-2 text-sm"
          : "my-1 space-y-2 overflow-hidden rounded-md border border-surface-700 bg-surface-800/50 p-3 text-sm"
      }
    >
      {blocks.map((block, i) => (
        <ToolOutputBlockView key={i} block={block} />
      ))}
    </div>
  );
}

const dataUri = (mimeType: string, data: string) => `data:${mimeType};base64,${data}`;
const ICON = "h-3.5 w-3.5";

function MediaPlaceholder({ icon, label }: { icon: ReactNode; label: string }) {
  return (
    <div className="flex items-center gap-2 text-meta text-text-secondary italic">
      <span className="text-text-dim">{icon}</span>
      {label}
    </div>
  );
}

function TextPre({ text }: { text: string }) {
  return (
    <CopyRow source={text} label="Copy text">
      <pre className="whitespace-pre-wrap break-words font-mono text-xs md:text-meta text-text-secondary">{text}</pre>
    </CopyRow>
  );
}

function LinkRow({ icon, label, ...anchor }: { icon: ReactNode; label: string } & React.ComponentProps<"a">) {
  return (
    <a {...anchor} className="flex items-center gap-2 text-xs md:text-meta text-accent-500 hover:underline">
      {icon}
      {label}
    </a>
  );
}

export function ToolOutputBlockView({ block }: { block: ToolOutputBlock }) {
  switch (block.kind) {
    case "text":
      return <TextPre text={block.text} />;
    case "image": {
      const label = `image (${block.mime_type})`;
      if (block.data) {
        return (
          <ExpandableImage
            src={dataUri(block.mime_type, block.data)}
            alt={label}
            className="max-h-80 max-w-full rounded border border-surface-700 object-contain"
          />
        );
      }
      const icon = <ImageIcon className={ICON} />;
      // A link, since the dashboard's content policy blocks images from other hosts.
      const href = block.uri ? safeUri(block.uri, SAFE_MEDIA_SCHEMES) : null;
      if (!href) return <MediaPlaceholder icon={icon} label={label} />;
      return <LinkRow href={href} target="_blank" rel="noreferrer" icon={icon} label={label} />;
    }
    case "audio":
      if (!block.data) {
        return <MediaPlaceholder icon={<Music className={ICON} />} label={`audio (${block.mime_type})`} />;
      }
      return <audio controls src={dataUri(block.mime_type, block.data)} className="w-full" />;
    case "resource_link": {
      const href = safeUri(block.uri, SAFE_LINK_SCHEMES);
      if (!href) {
        return <MediaPlaceholder icon={<LinkIcon className={ICON} />} label={`${block.name} (${block.uri})`} />;
      }
      return (
        <LinkRow href={href} target="_blank" rel="noreferrer" icon={<LinkIcon className={ICON} />} label={block.name} />
      );
    }
    case "resource": {
      if (block.text != null) return <TextPre text={block.text} />;
      // Blob bytes are offered as a download even when the uri is not fetchable.
      if (block.data) {
        const filename = block.uri.split("/").pop() || "resource";
        return (
          <LinkRow
            href={dataUri(block.mime_type ?? "application/octet-stream", block.data)}
            download={filename}
            icon={<FileDown className={ICON} />}
            label={filename}
          />
        );
      }
      const href = safeUri(block.uri, SAFE_LINK_SCHEMES);
      if (!href) return <MediaPlaceholder icon={<FileDown className={ICON} />} label={block.uri} />;
      return (
        <LinkRow href={href} target="_blank" rel="noreferrer" icon={<FileDown className={ICON} />} label={block.uri} />
      );
    }
    default:
      return null;
  }
}
