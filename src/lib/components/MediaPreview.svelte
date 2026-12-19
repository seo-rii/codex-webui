<script lang="ts">
  import { AudioLines, FileWarning, Minus, Plus, Scan } from "lucide-svelte";
  import { onMount, tick } from "svelte";

  import { createMediaSource, fitImageScale, type PreviewMedia } from "$lib/file-preview";
  import { m } from "$lib/paraglide/messages.js";

  let { media, name }: { media: PreviewMedia; name: string } = $props();

  let source = $state.raw<ReturnType<typeof createMediaSource> | null>(null);
  let failed = $state(false);
  let viewport = $state<HTMLDivElement>();
  let viewportWidth = $state(0);
  let viewportHeight = $state(0);
  let width = $state(0);
  let height = $state(0);
  let zoom = $state<number | null>(null);

  const image = $derived(media.type.startsWith("image/"));
  const fit = $derived(fitImageScale(width, height, viewportWidth - 32, viewportHeight - 32));
  const scale = $derived(zoom ?? fit);

  onMount(() => {
    const next = createMediaSource(media);
    source = next;
    return next.dispose;
  });

  function sizeLabel(bytes: number) {
    if (bytes < 1024) return `${bytes} B`;
    const mib = bytes >= 1024 * 1024;
    const value = bytes / (mib ? 1024 * 1024 : 1024);
    return `${value.toLocaleString(undefined, { maximumFractionDigits: 1 })} ${mib ? "MiB" : "KiB"}`;
  }

  async function setZoom(next: number | null) {
    if (!viewport) return;
    const centerX = (viewport.scrollLeft + viewport.clientWidth / 2) / viewport.scrollWidth;
    const centerY = (viewport.scrollTop + viewport.clientHeight / 2) / viewport.scrollHeight;
    zoom = next;
    await tick();
    if (!viewport) return;
    viewport.scrollLeft = viewport.scrollWidth * centerX - viewport.clientWidth / 2;
    viewport.scrollTop = viewport.scrollHeight * centerY - viewport.clientHeight / 2;
  }
</script>

<div class="media-preview" data-testid="file-media-preview">
  {#if failed}
    <div class="media-stage error" data-testid="file-preview-error" role="alert">
      <FileWarning size={26} />
      <span>{m.file_viewer_preview_unavailable()}</span>
    </div>
  {:else if source}
    {#if image}
      <!-- svelte-ignore a11y_no_noninteractive_tabindex (Allow keyboard scrolling when the zoomed image overflows.) -->
      <div
        class="media-stage image"
        role="region"
        aria-label={name}
        tabindex={scale > fit ? 0 : undefined}
        bind:this={viewport}
        bind:clientWidth={viewportWidth}
        bind:clientHeight={viewportHeight}
      >
        <img
          data-testid="file-preview-image"
          alt={name}
          decoding="async"
          src={source.url}
          bind:naturalWidth={width}
          bind:naturalHeight={height}
          style:width={width ? `${width * scale}px` : undefined}
          style:height={height ? `${height * scale}px` : undefined}
          onerror={() => { failed = true; }}
        />
      </div>
    {:else if media.type.startsWith("video/")}
      <div class="media-stage video">
        <!-- svelte-ignore a11y_media_has_caption (Local files may contain their own caption tracks.) -->
        <video
          data-testid="file-preview-video"
          src={source.url}
          aria-label={name}
          preload="metadata"
          controls
          playsinline
          onerror={() => { failed = true; }}
        ></video>
      </div>
    {:else}
      <div class="media-stage audio">
        <AudioLines size={40} strokeWidth={1.5} />
        <audio
          data-testid="file-preview-audio"
          src={source.url}
          aria-label={name}
          preload="metadata"
          controls
          onerror={() => { failed = true; }}
        ></audio>
      </div>
    {/if}
    <footer>
      <div class="metadata">
        <strong>{name.split(".").at(-1)?.toUpperCase()}</strong>
        {#if width && height}
          <span>{width} × {height}</span>
        {/if}
        <span>{sizeLabel(source.size)}</span>
      </div>
      {#if image && width && height}
        <div class="zoom">
          <button
            type="button"
            data-testid="file-preview-fit"
            aria-pressed={zoom === null}
            onclick={() => setZoom(null)}
          >
            <Scan size={15} />
            {m.file_viewer_fit()}
          </button>
          <button
            type="button"
            aria-label={m.file_viewer_zoom_out()}
            title={m.file_viewer_zoom_out()}
            disabled={scale <= 0.01}
            onclick={() => setZoom(Math.max(0.01, scale / 1.5))}
          >
            <Minus size={15} />
          </button>
          <button
            type="button"
            class="actual"
            data-testid="file-preview-actual-size"
            aria-label={m.file_viewer_actual_size()}
            title={m.file_viewer_actual_size()}
            onclick={() => setZoom(1)}
          >
            {Math.round(scale * 100)}%
          </button>
          <button
            type="button"
            aria-label={m.file_viewer_zoom_in()}
            title={m.file_viewer_zoom_in()}
            disabled={scale >= 8}
            onclick={() => setZoom(Math.min(8, scale * 1.5))}
          >
            <Plus size={15} />
          </button>
        </div>
      {/if}
    </footer>
  {/if}
</div>

<style>
  .media-preview {
    display: flex;
    flex-direction: column;
    height: 100%;
    color: var(--muted);
    background: var(--panel-soft);
  }

  .media-stage {
    display: flex;
    flex: 1;
    min-height: 0;
    align-items: center;
    justify-content: center;
  }

  .image {
    align-items: initial;
    justify-content: initial;
    overflow: auto;
    padding: 16px;
    background-image: repeating-conic-gradient(color-mix(in srgb, var(--line) 42%, transparent) 0 25%, transparent 0 50%);
    background-size: 24px 24px;
  }

  img {
    flex: none;
    max-width: none;
    margin: auto;
    box-shadow: 0 0 0 1px var(--line), 0 4px 20px -8px var(--shadow-color);
  }

  .video {
    background: #080a0e;
  }

  video {
    width: 100%;
    height: 100%;
    object-fit: contain;
  }

  .audio, .error {
    flex-direction: column;
    gap: 1rem;
    padding: 1rem;
    text-align: center;
    font-size: 0.875rem;
  }

  audio {
    width: min(32rem, 100%);
  }

  footer, .metadata, .zoom, button {
    display: flex;
    align-items: center;
    font-variant-numeric: tabular-nums;
    font-size: 0.75rem;
  }

  footer {
    justify-content: space-between;
    gap: 0.5rem;
    flex-wrap: wrap;
    min-height: 2.75rem;
    padding: 0.375rem 0.75rem;
    background: var(--panel-strong);
    border-top: 1px solid var(--line);
  }

  .metadata {
    flex-wrap: wrap;
    gap: 0.625rem;
  }

  strong {
    color: var(--ink);
  }

  .zoom {
    gap: 0.125rem;
  }

  button {
    justify-content: center;
    gap: 0.375rem;
    min-width: 2rem;
    height: 2rem;
    padding-inline: 0.5rem;
    border-radius: 0.5rem;
    color: var(--ink);
    font-weight: 600;
    cursor: pointer;
  }

  .actual {
    min-width: 3.625rem;
  }

  button:disabled {
    opacity: 0.4;
    cursor: default;
  }

  button:hover:not(:disabled), button[aria-pressed="true"] {
    background: var(--accent-soft);
    color: var(--ink-strong);
  }

  button:focus-visible, .image:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: -2px;
  }

  @container (max-width: 29rem) {
    footer {
      justify-content: center;
    }

    button {
      min-width: 2.5rem;
      height: 2.5rem;
    }
  }
</style>
