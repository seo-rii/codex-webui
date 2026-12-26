import MermaidWorker from "./markdown-mermaid.worker?worker";
import type { Diagram } from "./markdown-mermaid.worker";
import type { MarkdownCodeBlock } from "./markdown-renderer";
import { m } from "$lib/paraglide/messages.js";
import { subscribeThemeChange } from "$lib/theme";

// Serialize layouts so a long conversation needs at most one worker. Reclaim
// its grammars after a burst, and abandon layouts that fail to respond.
let worker: Worker | undefined;
let idleTimer: number | undefined;
let queue = Promise.resolve();

function closeWorker() {
  worker?.terminate();
  worker = undefined;
}

function draw(text: string, dark: boolean) {
  return new Promise<Diagram | null>((resolve) => {
    window.clearTimeout(idleTimer);
    const active = worker ??= new MermaidWorker();
    const timeout = window.setTimeout(fail, 20_000);
    function fail() {
      window.clearTimeout(timeout);
      closeWorker();
      resolve(null);
    }
    active.onerror = active.onmessageerror = fail;
    active.onmessage = ({ data }: MessageEvent<Diagram | null>) => {
      window.clearTimeout(timeout);
      idleTimer = window.setTimeout(closeWorker, 30_000);
      resolve(data);
    };
    active.postMessage({ text, dark });
  });
}

async function showDiagram(block: HTMLElement, dark: boolean) {
  const pre = block.querySelector("pre");
  const copy = block.querySelector("button[data-copy-code]");
  const text = pre?.querySelector("code")?.textContent;
  if (!pre || !copy || !text || text.length > 50_000 || !block.isConnected) return;
  const diagram = await draw(text, dark);
  if (!diagram || !block.isConnected) return;

  // Use an image, never inline SVG or Mermaid's interactive bindings. The
  // original code remains available to the existing copy action in both views.
  const image = new Image();
  image.alt = `Mermaid · ${diagram.diagramType}`;
  image.width = Math.ceil(diagram.width);
  image.src = `data:image/svg+xml;charset=utf-8,${encodeURIComponent(diagram.svg)}`;
  await image.decode();
  if (!block.isConnected || dark !== (document.documentElement.dataset.theme === "dark")) return;

  const preview = block.querySelector(".mermaid-preview");
  if (preview) {
    preview.replaceChildren(image);
    return;
  }
  const container = document.createElement("div");
  container.className = "mermaid-preview";
  container.append(image);
  pre.before(container);
  pre.hidden = true;
  const toggle = document.createElement("button");
  toggle.type = "button";
  toggle.className = "code-copy-button mermaid-toggle";
  toggle.textContent = m.file_viewer_source();
  toggle.addEventListener("click", () => {
    container.hidden = !container.hidden;
    pre.hidden = !container.hidden;
    toggle.textContent = pre.hidden ? m.file_viewer_source() : m.file_viewer_preview();
  });
  copy.before(toggle);
}

export function observeDiagrams(blocks: MarkdownCodeBlock[]) {
  // A closed disclosure or an offscreen turn shouldn't load Mermaid at all.
  const observer = new IntersectionObserver((entries) => {
    for (const entry of entries) {
      if (!entry.isIntersecting) continue;
      const block = entry.target as HTMLElement;
      observer.unobserve(block);
      const theme = document.documentElement.dataset.theme === "dark" ? "dark" : "light";
      if (block.dataset.diagramTheme === theme) continue;
      block.dataset.diagramTheme = theme;
      queue = queue.then(() => showDiagram(block, theme === "dark")).catch(() => {
        // Worker loading and image decoding failures leave copyable source.
      });
    }
  }, { rootMargin: "200px" });
  function observe() {
    for (const { node } of blocks) {
      const block = node.closest(".mermaid-block");
      if (block) observer.observe(block);
    }
  }
  observe();
  const unsubscribe = subscribeThemeChange(observe);
  return () => {
    observer.disconnect();
    unsubscribe();
  };
}
