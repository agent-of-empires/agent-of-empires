import { useEffect, useRef, useState, type ReactNode } from "react";
import { FileDown, Image as ImageIcon, Link as LinkIcon, Music } from "lucide-react";

import type { ToolOutputBlock } from "../../lib/acpTypes";
import { fileToBase64 } from "../../lib/api";
import { openInNewTab } from "../../lib/openInNewTab";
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

function MediaPlaceholder({ icon, label }: { icon: ReactNode; label: ReactNode }) {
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

function StoredMediaView({
  url,
  mimeType,
  icon,
  label,
  className,
  size,
  children,
}: {
  url: string;
  mimeType: string;
  icon: ReactNode;
  label: string;
  className: string;
  size?: [width: number, height: number];
  children: (src: string) => ReactNode;
}) {
  const box = useRef<HTMLDivElement>(null);
  const [near, setNear] = useState(() => typeof IntersectionObserver === "undefined");
  const [loaded, setLoaded] = useState<{ src: string } | "failed" | "missing" | null>(null);

  useEffect(() => {
    const el = box.current;
    if (near || !el) return;
    const observer = new IntersectionObserver(
      (entries) => {
        if (entries.some((entry) => entry.isIntersecting)) setNear(true);
      },
      // rootMargin only widens the root, and the transcript scrolls inside its own viewport.
      { root: el.closest('[data-testid="acp-viewport"]'), rootMargin: "800px 0px" },
    );
    observer.observe(el);
    return () => observer.disconnect();
  }, [near]);

  useEffect(() => {
    if (!near || loaded !== null) return;
    let live = true;
    const load = async () => {
      try {
        const res = await fetch(url);
        if (!res.ok) return res.status === 404 ? "missing" : "failed";
        return { src: dataUri(mimeType, await fileToBase64(await res.blob())) };
      } catch {
        return "failed";
      }
    };
    void load().then((next) => {
      if (live) setLoaded(next);
    });
    return () => {
      live = false;
    };
  }, [near, loaded, url, mimeType]);

  if (loaded === "failed") {
    return (
      <button type="button" onClick={() => setLoaded(null)} className="block min-h-11 cursor-pointer md:min-h-8">
        <MediaPlaceholder
          icon={icon}
          label={
            <span>
              {label} couldn't load. <span className="text-accent-500 underline">Try again</span>
            </span>
          }
        />
      </button>
    );
  }
  if (loaded === "missing") return <MediaPlaceholder icon={icon} label={label} />;
  return (
    <div ref={box} className={className} style={size && boxStyle(size)}>
      {loaded ? children(loaded.src) : <MediaPlaceholder icon={icon} label={label} />}
    </div>
  );
}

/** The space `max-h-80 max-w-full` leaves an image of this size, held before and after it loads. */
const boxStyle = ([width, height]: [number, number]) => ({
  width: `min(100%, ${width}px, ${(20 * width) / height}rem)`,
  aspectRatio: `${width} / ${height}`,
});

function StoredFile({ url, name }: { url: string; name: string }) {
  const [failure, setFailure] = useState<string | null>(null);
  const download = async () => {
    setFailure(null);
    const result = await openInNewTab(url, name, true);
    if (result.ok) return;
    setFailure(
      result.status === 404
        ? "Couldn't download this file. It is no longer stored."
        : "Couldn't download this file. Click its name to try again.",
    );
  };
  return (
    <div>
      <button
        type="button"
        onClick={() => void download()}
        className="flex min-h-11 cursor-pointer items-center gap-2 text-xs md:min-h-0 md:text-meta text-accent-500 hover:underline"
      >
        <FileDown className={ICON} />
        {name}
      </button>
      {failure && (
        <div role="alert" className="text-xs md:text-meta text-status-error-text">
          {failure}
        </div>
      )}
    </div>
  );
}

function ToolOutputBlockView({ block }: { block: ToolOutputBlock }) {
  switch (block.kind) {
    case "text":
      return <TextPre text={block.text} />;
    case "image": {
      const label = `image (${block.mime_type})`;
      const alt = `tool output ${label}`;
      const icon = <ImageIcon className={ICON} />;
      const image = (src: string) => (
        <ExpandableImage
          src={src}
          alt={alt}
          className="max-h-80 max-w-full rounded border border-surface-700 object-contain"
        />
      );
      if (!block.data && block.url) {
        const size = block.stored?.size;
        return (
          <StoredMediaView
            key={block.url}
            url={block.url}
            mimeType={block.mime_type}
            icon={icon}
            label={label}
            size={size}
            className={size ? "overflow-hidden rounded border border-surface-700" : "min-h-40"}
          >
            {(src) =>
              size ? (
                <ExpandableImage
                  src={src}
                  alt={alt}
                  wrapperClassName="h-full w-full"
                  className="h-full w-full object-contain"
                />
              ) : (
                image(src)
              )
            }
          </StoredMediaView>
        );
      }
      const src = block.data
        ? dataUri(block.mime_type, block.data)
        : block.uri
          ? safeUri(block.uri, SAFE_MEDIA_SCHEMES)
          : null;
      return src ? image(src) : <MediaPlaceholder icon={icon} label={label} />;
    }
    case "audio": {
      const label = `audio (${block.mime_type})`;
      const icon = <Music className={ICON} />;
      const audio = (src: string) => <audio controls src={src} className="w-full" />;
      if (block.data) return audio(dataUri(block.mime_type, block.data));
      if (!block.url) return <MediaPlaceholder icon={icon} label={label} />;
      return (
        <StoredMediaView
          key={block.url}
          url={block.url}
          mimeType={block.mime_type}
          icon={icon}
          label={label}
          className="min-h-14"
        >
          {audio}
        </StoredMediaView>
      );
    }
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
      const filename = block.uri.split("/").pop() || "resource";
      if (block.data) {
        return (
          <LinkRow
            href={dataUri(block.mime_type ?? "application/octet-stream", block.data)}
            download={filename}
            icon={<FileDown className={ICON} />}
            label={filename}
          />
        );
      }
      if (block.url) return <StoredFile key={block.url} url={block.url} name={filename} />;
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
