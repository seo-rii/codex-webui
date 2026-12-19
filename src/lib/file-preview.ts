import type { EditableFilePayload } from "$lib/types";

type FileRead = { file: EditableFilePayload; saveError?: unknown };
type FileRequest = () => Promise<EditableFilePayload>;

// Text reads use the websocket and cannot be cancelled when the view unmounts.
// Reuse only in-flight requests from this tab. Reopening a path gets a fresh
// tab object, and even the same tab revalidates after a request has settled.
const reads = new WeakMap<object, Promise<FileRead>>();
const writes = new WeakMap<object, Promise<EditableFilePayload>>();

export function readFileTab(tab: object, load: FileRequest): Promise<FileRead> {
  const existing = reads.get(tab);
  if (existing) return existing;
  const saving = writes.get(tab);
  const pending = (saving
    ? saving.then(file => ({ file }), async saveError => ({ file: await load(), saveError }))
    : load().then(file => ({ file }))
  ).finally(() => reads.delete(tab));
  reads.set(tab, pending);
  return pending;
}

export function saveFileTab(tab: object, save: FileRequest) {
  const pending = save().finally(() => writes.delete(tab));
  writes.set(tab, pending);
  return pending;
}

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
