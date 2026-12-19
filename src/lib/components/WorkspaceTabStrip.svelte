<script lang="ts">
  import { Activity, Brain, FileDiff, FileText, GitBranch, History, Layout, MessageSquare, Monitor, Settings, Terminal, X } from "lucide-svelte";

  import { m } from "$lib/paraglide/messages.js";

  type WorkspaceTab = {
    id: string;
    label: string;
    kind: "chat" | "tasks" | "git" | "settings" | "computer" | "diagnostics" | "memory" | "git-diff" | "code-diff" | "file" | "terminal";
  };

  let {
    tabs,
    activeTabId,
    onActivate,
    onClose
  }: {
    tabs: WorkspaceTab[];
    activeTabId: string;
    onActivate: (tabId: string) => void;
    onClose: (tabId: string, kind: WorkspaceTab["kind"]) => void | Promise<void>;
  } = $props();

  const icons = {
    chat: MessageSquare,
    tasks: History,
    git: GitBranch,
    settings: Settings,
    computer: Monitor,
    diagnostics: Activity,
    memory: Brain,
    "git-diff": FileDiff,
    "code-diff": Layout,
    file: FileText,
    terminal: Terminal
  };

  let strip = $state<HTMLDivElement>();

  $effect(() => {
    const index = tabs.findIndex((tab) => tab.id === activeTabId);
    strip?.children[index]?.scrollIntoView({ inline: "nearest", block: "nearest" });
  });
</script>

<div class="workspace-tab-strip flex items-stretch gap-1 overflow-x-auto px-2 sm:px-4 scrollbar-none" bind:this={strip}>
  {#each tabs as tab (tab.id)}
    {@const Icon = icons[tab.kind]}
    <div class="tab" class:active={activeTabId === tab.id}>
      <button
        type="button"
        class="tab-label"
        aria-pressed={activeTabId === tab.id}
        onclick={() => onActivate(tab.id)}
        title={tab.label}
      >
        <Icon size={15} class="shrink-0" />
        <span class="truncate">{tab.label}</span>
      </button>
      {#if tab.id !== "chat"}
        <button
          type="button"
          class="tab-close"
          aria-label={`${m.close()} ${tab.label}`}
          title={m.close()}
          onclick={() => void onClose(tab.id, tab.kind)}
        >
          <X size={14} />
        </button>
      {/if}
    </div>
  {/each}
</div>

<style>
  .workspace-tab-strip {
    flex: none;
    border-bottom: 1px solid var(--line);
    background: var(--panel-soft);
  }

  .tab, button {
    display: flex;
    align-items: center;
  }

  .tab {
    flex: none;
    max-width: min(16rem, 68vw);
    color: var(--muted);
  }

  .tab.active {
    background: var(--panel-strong);
    box-shadow: inset 0 -2px var(--accent);
    color: var(--ink-strong);
  }

  .tab-label {
    min-width: 0;
    height: 2.625rem;
    gap: 0.5rem;
    padding-inline: 0.75rem;
    font-size: 0.8125rem;
    font-weight: 550;
  }

  button:hover {
    color: var(--ink-strong);
  }

  button:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: -2px;
  }

  .tab-close {
    flex: none;
    justify-content: center;
    width: 1.875rem;
    height: 1.875rem;
    margin-right: 0.25rem;
    border-radius: 0.5rem;
  }

  .tab-close:hover {
    background: var(--line);
  }
</style>
