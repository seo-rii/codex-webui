<script lang="ts">
  import {
    Download, Edit3, Eye, FileAudio, FileDiff, FileImage, FileText, FileVideo, FileWarning,
    GitBranch, RefreshCw, Save, X
  } from "lucide-svelte";

  import { api } from "$lib/api";
  import MarkdownMessage from "$lib/components/MarkdownMessage.svelte";
  import MediaPreview from "$lib/components/MediaPreview.svelte";
  import { filePreviewType, readFileTab, saveFileTab, type BinaryMedia, type PreviewMedia } from "$lib/file-preview";
  import { m } from "$lib/paraglide/messages.js";
  import type { EditableFilePayload } from "$lib/types";
  import { describeUiError } from "$lib/ui-errors";

  type FileTab = { draft: string | null };

  let {
    tab,
    filePath,
    draft = $bindable(null),
    readOnly = false,
    onSaved,
    onClose,
    onOpenDiff,
    onOpenGit,
    onOpenLocalPath
  }: {
    tab: FileTab;
    filePath: string;
    draft?: string | null;
    readOnly?: boolean;
    onSaved: (tab: FileTab, text: string) => void;
    onClose: () => void | Promise<void>;
    onOpenDiff?: (filePath: string) => void | Promise<void>;
    onOpenGit?: (filePath: string) => void | Promise<void>;
    onOpenLocalPath?: (href: string) => void | Promise<void>;
  } = $props();

  let payload = $state.raw<EditableFilePayload | null>(null);
  let binary = $state.raw<BinaryMedia | null>(null);
  const editorValue = $derived(draft ?? payload?.content ?? "");
  let loading = $state(true);
  let downloading = $state(false);
  let saving = $state(false);
  let loadError = $state("");
  let errorText = $state("");
  let noticeText = $state("");
  let mode = $state<"preview" | "source" | "edit">("source");
  let panelHeight = $state(0);
  let retry = $state(0);
  let currentRequest: AbortController;

  const activePath = $derived(payload?.path || filePath.trim());
  const displayName = $derived(payload?.displayName || activePath.split(/[\\/]/u).at(-1) || activePath);
  const previewType = $derived(filePreviewType(filePath.trim()));
  const dirty = $derived(Boolean(payload && editorValue !== payload.content));
  const canEdit = $derived(Boolean(payload?.writable && !readOnly));
  const media = $derived<PreviewMedia | null>(
    mode === "preview" && payload && previewType === "image/svg+xml"
      ? { type: previewType, content: editorValue }
      : binary
  );

  $effect(() => {
    retry;
    const request = new AbortController();
    currentRequest = request;
    void loadFile(filePath.trim(), previewType, request.signal);
    return () => request.abort();
  });

  async function loadFile(path: string, type: ReturnType<typeof filePreviewType>, signal: AbortSignal) {
    loading = true;
    saving = false;
    downloading = false;
    payload = null;
    binary = null;
    loadError = "";
    errorText = "";
    noticeText = "";
    mode = type ? "preview" : "source";
    try {
      if (type && type !== "text/markdown" && type !== "image/svg+xml") {
        const { blob } = await api.downloadEditableFile(path, { preview: true, signal });
        if (!signal.aborted) binary = { type, content: blob };
      } else {
        const { file: next, saveError } = await readFileTab(tab, () => api.getEditableFile(path));
        if (signal.aborted) return;
        payload = next;
        if (saveError) errorText = describeUiError(saveError);
        if (draft === next.content) draft = null;
      }
    } catch (error) {
      if (signal.aborted) return;
      loadError = error instanceof RangeError ? m.file_viewer_preview_too_large() : describeUiError(error);
    } finally {
      if (!signal.aborted) loading = false;
    }
  }

  async function saveFile() {
    if (!payload || !canEdit || !dirty || saving) return;
    const { signal } = currentRequest;
    const { path } = payload;
    const submitted = editorValue;
    const owner = tab;
    const saved = onSaved;
    saving = true;
    errorText = "";
    noticeText = "";
    try {
      const next = await saveFileTab(owner, () => api.saveEditableFile(path, submitted));
      // A successful write outlives this view if the user switched tabs.
      saved(owner, submitted);
      if (signal.aborted) return;
      payload = next;
      if (mode === "edit" && draft === null) mode = "source";
    } catch (error) {
      if (!signal.aborted) errorText = describeUiError(error);
    } finally {
      if (!signal.aborted) saving = false;
    }
  }

  async function downloadFile() {
    if (downloading || !activePath) return;
    const { signal } = currentRequest;
    const name = displayName;
    downloading = true;
    errorText = "";
    noticeText = "";
    try {
      const { blob, filename } = binary
        ? { blob: binary.content, filename: name }
        : await api.downloadEditableFile(activePath);
      const url = URL.createObjectURL(blob);
      const anchor = document.createElement("a");
      anchor.href = url;
      anchor.download = filename || name;
      anchor.rel = "noopener";
      document.body.append(anchor);
      anchor.click();
      anchor.remove();
      window.setTimeout(() => URL.revokeObjectURL(url), 1000);
      if (!signal.aborted) noticeText = m.file_viewer_download_started();
    } catch (error) {
      if (!signal.aborted) errorText = `${m.file_viewer_download_failed()} ${describeUiError(error)}`;
    } finally {
      if (!signal.aborted) downloading = false;
    }
  }
</script>

{#snippet spinner()}
  <div class="empty" role="status">
    <RefreshCw size={18} class="motion-safe:animate-spin" />
    <span>{m.loading_file()}</span>
  </div>
{/snippet}

<div class="file-workspace" data-testid="file-workspace">
  <div class="file-workspace__inner">
    <header>
      <div class="title">
        <span class="file-icon">
          {#if previewType?.startsWith("image/")}
            <FileImage size={19} />
          {:else if previewType?.startsWith("video/")}
            <FileVideo size={19} />
          {:else if previewType?.startsWith("audio/")}
            <FileAudio size={19} />
          {:else}
            <FileText size={19} />
          {/if}
        </span>
        <div class="min-w-0">
          <h2 title={displayName}>{displayName}</h2>
          <p title={activePath}>{activePath}</p>
        </div>
      </div>

      {#if payload}
        <div class="modes">
          <div class="segments">
            {#if previewType}
              <button type="button" data-testid="file-preview-mode" aria-pressed={mode === "preview"} onclick={() => { mode = "preview"; }}>
                <Eye size={15} />
                <span>{m.file_viewer_preview()}</span>
              </button>
            {/if}
            <button type="button" data-testid="file-source-mode" aria-pressed={mode === "source"} onclick={() => { mode = "source"; }}>
              <FileText size={15} />
              <span>{m.file_viewer_source()}</span>
            </button>
            {#if canEdit}
              <button type="button" data-testid="file-edit-mode" aria-pressed={mode === "edit"} onclick={() => { mode = "edit"; }}>
                <Edit3 size={15} />
                <span>{m.edit()}</span>
              </button>
            {/if}
          </div>
          {#if canEdit && (mode === "edit" || dirty)}
            <button type="button" class="save" data-testid="file-save" disabled={!dirty || saving} onclick={saveFile}>
              {#if saving}
                <RefreshCw size={15} class="motion-safe:animate-spin" />
                {m.saving()}
              {:else}
                <Save size={15} />
                {m.save()}
              {/if}
            </button>
          {/if}
        </div>
      {/if}

      <div class="actions">
        {#if onOpenDiff}
          <button type="button" title={m.diff()} aria-label={m.diff()} onclick={() => void onOpenDiff(activePath)}>
            <FileDiff size={16} />
            <span>{m.diff()}</span>
          </button>
        {/if}
        {#if onOpenGit}
          <button type="button" title={m.file_viewer_open_git()} aria-label={m.file_viewer_open_git()} onclick={() => void onOpenGit(activePath)}>
            <GitBranch size={16} />
            <span>{m.file_viewer_open_git()}</span>
          </button>
        {/if}
        <button
          type="button"
          class="download"
          data-testid="file-download"
          disabled={downloading || loading}
          title={m.file_viewer_download()}
          aria-label={downloading ? m.file_viewer_downloading() : m.file_viewer_download()}
          onclick={downloadFile}
        >
          {#if downloading}
            <RefreshCw size={16} class="motion-safe:animate-spin" />
            <span>{m.file_viewer_downloading()}</span>
          {:else}
            <Download size={16} />
            <span>{m.file_viewer_download()}</span>
          {/if}
        </button>
        <button type="button" class="close" title={m.close()} aria-label={m.close()} onclick={() => void onClose()}>
          <X size={18} />
        </button>
      </div>
    </header>

    {#if errorText}
      <div class="message error" role="alert">{errorText}</div>
    {:else if noticeText}
      <div class="message" role="status">{noticeText}</div>
    {/if}

    <div class="panel" bind:clientHeight={panelHeight} aria-busy={loading}>
      {#if loading}
        {@render spinner()}
      {:else if loadError}
        <div class="empty" data-testid="file-preview-error" role="alert">
          <FileWarning size={24} />
          <span>{loadError}</span>
          <button type="button" onclick={() => { retry += 1; }}>
            <RefreshCw size={14} />
            {m.reload()}
          </button>
        </div>
      {:else if media}
        {#key media}
          <MediaPreview {media} name={displayName} />
        {/key}
      {:else if payload && mode === "preview"}
        <div class="markdown">
          <MarkdownMessage text={editorValue} {onOpenLocalPath} />
        </div>
      {:else if payload}
        {#await import("$lib/components/MonacoTextEditor.svelte")}
          {@render spinner()}
        {:then { default: Editor }}
          <Editor
            bind:value={() => editorValue, (value) => { draft = value === payload?.content ? null : value; }}
            height={panelHeight}
            path={activePath}
            readonly={mode !== "edit" || !canEdit || saving}
          />
        {:catch error}
          <div class="empty" role="alert">{describeUiError(error)}</div>
        {/await}
      {/if}
    </div>
  </div>
</div>

<style>
  .file-workspace {
    display: flex;
    height: 100%;
    padding: clamp(0.5rem, 1.5vw, 1.25rem);
    background: var(--bg);
    color: var(--ink);
  }

  .file-workspace__inner {
    container-type: inline-size;
    display: flex;
    flex-direction: column;
    width: min(100%, 88rem);
    min-width: 0;
    margin-inline: auto;
    overflow: hidden;
    border: 1px solid var(--line);
    border-radius: var(--radius-xl);
    background: var(--panel-strong);
    box-shadow: 0 3px 14px -12px var(--shadow-color);
  }

  header {
    display: grid;
    grid-template-columns: minmax(0, 1fr) auto auto;
    align-items: center;
    gap: 0.75rem;
    padding: 0.75rem 0.875rem;
    border-bottom: 1px solid var(--line);
  }

  .title, .file-icon, .modes, .segments, .actions, button {
    display: flex;
    align-items: center;
  }

  .title {
    min-width: 0;
    gap: 0.625rem;
  }

  .file-icon {
    flex: none;
    justify-content: center;
    width: 2.25rem;
    height: 2.25rem;
    color: var(--accent);
    background: var(--accent-soft);
    border-radius: var(--radius-lg);
  }

  h2, p {
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  h2 {
    color: var(--ink-strong);
    font-size: 0.9375rem;
    font-weight: 650;
  }

  p {
    color: var(--muted);
    font-size: 0.75rem;
  }

  .actions {
    grid-column: 3;
    grid-row: 1;
    gap: 0.25rem;
  }

  .modes {
    flex-wrap: wrap;
    gap: 0.5rem;
  }

  .segments {
    gap: 0.125rem;
    padding: 0.1875rem;
    border-radius: 0.625rem;
    background: var(--panel-soft);
    border: 1px solid var(--line);
  }

  button {
    justify-content: center;
    gap: 0.375rem;
    min-width: 2rem;
    min-height: 2rem;
    padding-inline: 0.625rem;
    border-radius: 0.4375rem;
    color: var(--ink);
    white-space: nowrap;
    font-size: 0.75rem;
    font-weight: 600;
    cursor: pointer;
  }

  button:hover:not(:disabled) {
    background: var(--accent-soft);
  }

  button:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: 1px;
  }

  button[aria-pressed="true"] {
    color: var(--ink-strong);
    background: var(--panel-strong);
    box-shadow: 0 0 0 1px var(--line), 0 1px 4px -2px var(--shadow-color);
  }

  button:disabled {
    opacity: 0.5;
    cursor: default;
  }

  .save, .save:hover:not(:disabled) {
    color: var(--panel-strong);
    background: var(--ink-strong);
  }

  .download, .empty button {
    border: 1px solid var(--line);
  }

  .close {
    padding-inline: 0.375rem;
  }

  .message {
    padding: 0.5rem 0.875rem;
    font-size: 0.8125rem;
    background: var(--accent-soft);
    overflow-wrap: anywhere;
  }

  .error {
    color: var(--danger);
    background: color-mix(in srgb, var(--danger) 8%, transparent);
  }

  .panel {
    flex: 1;
    min-height: 0;
    overflow: auto;
  }

  .markdown {
    max-width: 56rem;
    margin: auto;
    padding: clamp(1rem, 4vw, 2.5rem);
    --markdown-body-fg: var(--ink);
  }

  .empty {
    display: flex;
    height: 100%;
    align-items: center;
    justify-content: center;
    flex-direction: column;
    padding: 1rem;
    gap: 0.75rem;
    text-align: center;
    color: var(--muted);
    font-size: 0.875rem;
    overflow-wrap: anywhere;
  }

  @container (max-width: 61rem) {
    .actions button {
      padding-inline: 0.375rem;
    }

    .actions span {
      display: none;
    }
  }

  @container (max-width: 48rem) {
    header {
      grid-template-columns: minmax(0, 1fr) auto;
      padding: 0.625rem;
      gap: 0.5rem;
    }

    .actions {
      grid-column: 2;
    }

    .modes {
      grid-column: 1 / -1;
    }

    .actions button {
      min-width: 2.25rem;
      min-height: 2.25rem;
    }
  }

  @container (max-width: 29rem) {
    .file-icon, .segments :global(svg) {
      display: none;
    }

    .segments {
      flex-wrap: wrap;
    }

    .segments button {
      padding-inline: 0.4375rem;
    }
  }
</style>
