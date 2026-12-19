<script lang="ts">
  import { onMount, untrack } from "svelte";

  import { loadMonaco } from "$lib/monaco";
  import { getResolvedTheme, subscribeThemeChange } from "$lib/theme";
  import { describeUiError } from "$lib/ui-errors";

  let {
    value = $bindable(""),
    path,
    height = 320,
    readonly = false
  }: {
    value: string;
    path: string;
    height?: number;
    readonly?: boolean;
  } = $props();

  let container = $state<HTMLDivElement | null>(null);
  let monaco = $state.raw<typeof import("monaco-editor") | null>(null);
  let loadError = $state("");

  function getMonacoTheme() {
    return getResolvedTheme() === "dark" ? "vs-dark" : "vs";
  }

  onMount(() => {
    let disposed = false;
    void loadMonaco().then((loaded) => {
      if (!disposed) monaco = loaded;
    }).catch((error) => {
      if (!disposed) loadError = describeUiError(error);
    });
    return () => { disposed = true; };
  });

  $effect(() => {
    const engine = monaco;
    if (!engine || !container) return;
    const editor = engine.editor.create(container, {
      model: null,
      automaticLayout: true,
      minimap: { enabled: false },
      theme: getMonacoTheme(),
      lineNumbers: "on",
      scrollBeyondLastLine: false,
      readOnly: true
    });
    const releaseThemeChange = subscribeThemeChange(() => engine.editor.setTheme(getMonacoTheme()));

    $effect(() => {
      editor.updateOptions({ readOnly: readonly });
    });

    // Only a new path needs a new model. Typing and switching edit mode
    // must keep the existing cursor, selection and undo history intact.
    $effect(() => {
      let text = untrack(() => value);
      const model = engine.editor.createModel(text, undefined, engine.Uri.file(path));
      editor.setModel(model);
      let syncing = false;
      const subscription = model.onDidChangeContent(() => {
        if (syncing) return;
        text = model.getValue();
        value = text;
      });

      $effect(() => {
        if (value === text) return;
        syncing = true;
        try {
          text = value;
          model.setValue(text);
        } finally {
          syncing = false;
        }
      });

      return () => {
        subscription.dispose();
        model.dispose();
      };
    });

    return () => {
      releaseThemeChange();
      editor.dispose();
    };
  });
</script>

{#if loadError}
  <div role="alert">{loadError}</div>
{:else}
  <div bind:this={container} class="monaco-surface" style={`height:${height}px`}></div>
{/if}

<style>
  .monaco-surface {
    min-height: 0;
    overflow: hidden;
  }
</style>
