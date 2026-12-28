/** A file size as a file manager shows it: "512 B", "212 KB", "1.4 MB", with 1 KB = 1024 bytes. */
export function formatFileSize(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${Math.round(bytes / 1024)} KB`;
  const mb = bytes / (1024 * 1024);
  return `${mb < 10 ? mb.toFixed(1) : Math.round(mb)} MB`;
}

/** A sent image's caption, "390 × 844 · 212 KB"; either half alone while the other is unknown. */
export function attachmentCaption(pixels: { width: number; height: number } | undefined, bytes?: number): string {
  return [pixels && `${pixels.width} × ${pixels.height}`, bytes === undefined ? undefined : formatFileSize(bytes)]
    .filter(Boolean)
    .join(" · ");
}
