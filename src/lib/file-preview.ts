const mediaTypes = {
  png: "image/png",
  apng: "image/apng",
  jpg: "image/jpeg",
  jpeg: "image/jpeg",
  jfif: "image/jpeg",
  gif: "image/gif",
  webp: "image/webp",
  avif: "image/avif",
  bmp: "image/bmp",
  ico: "image/x-icon",
  mp3: "audio/mpeg",
  wav: "audio/wav",
  ogg: "audio/ogg",
  oga: "audio/ogg",
  opus: "audio/ogg",
  flac: "audio/flac",
  m4a: "audio/mp4",
  aac: "audio/aac",
  weba: "audio/webm",
  mp4: "video/mp4",
  m4v: "video/mp4",
  webm: "video/webm",
  ogv: "video/ogg",
  mov: "video/quicktime"
} as const;

export type BinaryMedia = { type: (typeof mediaTypes)[keyof typeof mediaTypes]; content: Blob };
export type PreviewMedia = BinaryMedia | { type: "image/svg+xml"; content: string };

export function filePreviewType(path: string): PreviewMedia["type"] | "text/markdown" | null {
  const extension = /\.([^./\\]+)$/u.exec(path)?.[1]?.toLowerCase();
  if (!extension) return null;
  if (extension === "svg") return "image/svg+xml";
  if (["md", "mdown", "markdown", "mdx"].includes(extension)) return "text/markdown";
  return Object.hasOwn(mediaTypes, extension) ? mediaTypes[extension as keyof typeof mediaTypes] : null;
}

export function createMediaSource(media: PreviewMedia) {
  if (media.type === "image/svg+xml") {
    // An SVG opened separately must not become a same-origin document.
    return {
      url: `data:image/svg+xml;charset=utf-8,${encodeURIComponent(media.content)}`,
      size: new Blob([media.content]).size,
      dispose: undefined
    };
  }

  const { content, type } = media;
  const url = URL.createObjectURL(content.slice(0, content.size, type));
  return { url, size: content.size, dispose: () => URL.revokeObjectURL(url) };
}

export function fitImageScale(width: number, height: number, availableWidth: number, availableHeight: number) {
  if (!width || !height || availableWidth <= 0 || availableHeight <= 0) return 1;
  return Math.min(1, availableWidth / width, availableHeight / height);
}
