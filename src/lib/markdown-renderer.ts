import { Lexer, Marked, Renderer } from "marked";

const copyLabelMarker = "__CODEX_WEBUI_COPY_CODE_LABEL__";
const markdownAllowedTags = new Set([
  "a",
  "blockquote",
  "br",
  "button",
  "code",
  "details",
  "div",
  "em",
  "h1",
  "h2",
  "h3",
  "h4",
  "hr",
  "img",
  "li",
  "ol",
  "p",
  "path",
  "pre",
  "span",
  "strong",
  "summary",
  "svg",
  "table",
  "tbody",
  "td",
  "th",
  "thead",
  "tr",
  "ul"
]);
const markdownGlobalAttributes = new Set(["aria-hidden", "aria-label", "class", "title"]);
const markdownTagAttributes = new Map([
  ["a", new Set(["href", "rel", "target"])],
  ["button", new Set(["data-copy-code", "data-copy-label", "type"])],
  ["details", new Set(["open"])],
  ["img", new Set(["alt", "loading", "src"])],
  ["path", new Set(["d", "stroke-linecap", "stroke-linejoin", "stroke-width"])],
  ["span", new Set(["data-copy-code-label"])],
  ["svg", new Set(["fill", "stroke", "viewbox"])]
]);

function escapeHtml(value: string) {
  return value
    .replaceAll("&", "&amp;")
    .replaceAll("<", "&lt;")
    .replaceAll(">", "&gt;")
    .replaceAll('"', "&quot;")
    .replaceAll("'", "&#39;");
}

function safeHref(value: string) {
  const trimmed = value.trim();
  if (!trimmed) {
    return null;
  }
  if (trimmed.startsWith("/") || trimmed.startsWith("./") || trimmed.startsWith("../") || trimmed.startsWith("#")) {
    return trimmed;
  }
  try {
    const parsed = new URL(trimmed, "http://localhost");
    if (["http:", "https:", "mailto:"].includes(parsed.protocol)) {
      return trimmed;
    }
  } catch {
    return null;
  }
  return null;
}

export function isLocalFileLink(href: string) {
  return Boolean(href) && !/^(?:[a-z][a-z\d+.-]*:|[?#\\]|\/[\\/])/iu.test(href);
}

export function resolveLocalFileLink(href: string, directory: string) {
  const raw = href.split(/[?#]/u, 1)[0].replace(/:\d+(?::\d+)?$/u, "");
  let path = raw;
  try {
    path = decodeURIComponent(raw);
  } catch {
    // A literal '%' is valid in a file name.
  }
  if (path.startsWith("/")) return path.replace(/^\/(?=[A-Za-z]:\/)/u, "");
  return directory ? `${directory.replace(/[\\/]+$/u, "")}/${path.replace(/^\.\//u, "")}` : path;
}

const renderer = new Renderer();

// Marked also emits a code token for a streaming, unfinished fence. Wait for
// its matching delimiter before submitting any source to the diagram worker.
function hasClosingFence(raw: string) {
  const opening = /^ {0,3}(`{3,}|~{3,})/u.exec(raw)?.[1];
  const closing = /\n {0,3}(`{3,}|~{3,})[ \t]*\n*$/u.exec(raw)?.[1];
  return opening && closing?.startsWith(opening);
}

renderer.code = function ({ text: code, lang, raw }) {
  const normalizedLanguage = lang?.trim().toLowerCase() ?? "";
  const languageClass = normalizedLanguage ? ` language-${escapeHtml(normalizedLanguage)}` : "";
  const languageLabel = normalizedLanguage || "text";
  const diagram = /^mermaid(?:\s|$)/u.test(normalizedLanguage) && hasClosingFence(raw);

  return `<div class="code-block${diagram ? " mermaid-block" : ""} group relative my-4 rounded-xl overflow-hidden border border-gray-200 bg-gray-50/50">
    <div class="flex items-center justify-between px-4 py-1.5 bg-gray-100/50 border-b border-gray-200 text-[10px] font-bold text-gray-500 uppercase tracking-widest">
      <span>${escapeHtml(languageLabel)}</span>
      <button aria-label="${copyLabelMarker}" class="code-copy-button" data-copy-code data-copy-label="${copyLabelMarker}" title="${copyLabelMarker}" type="button">
        <svg aria-hidden="true" class="code-copy-button__icon" fill="none" stroke="currentColor" viewBox="0 0 24 24">
          <path d="M8 7a2 2 0 0 1 2-2h8a2 2 0 0 1 2 2v8a2 2 0 0 1-2 2h-8a2 2 0 0 1-2-2V7Z" stroke-linecap="round" stroke-linejoin="round" stroke-width="1.8"></path>
          <path d="M16 19H6a2 2 0 0 1-2-2V7" stroke-linecap="round" stroke-linejoin="round" stroke-width="1.8"></path>
        </svg>
        <span data-copy-code-label>${copyLabelMarker}</span>
      </button>
    </div>
    <pre class="p-4 overflow-x-auto text-sm leading-relaxed"><code class="hljs${languageClass}">${escapeHtml(code)}</code></pre>
  </div>`;
};

renderer.html = function ({ text: html }) {
  return `<span>${escapeHtml(html)}</span>`;
};

renderer.link = function ({ href, title, tokens }) {
  const safe = safeHref(href);
  // A local image normally opens a file tab. Inside a link, keep its label
  // and the enclosing link's destination instead of nesting two anchors.
  const body = this.parser.parseInline(tokens.map((token) => {
    if (token.type !== "image" || !isLocalFileLink(token.href)) return token;
    return { type: "text" as const, raw: token.raw, text: token.text || token.href };
  }));
  if (!safe) {
    return `<span>${body}</span>`;
  }
  const titleAttr = title ? ` title="${escapeHtml(title)}"` : "";
  const isLocal = isLocalFileLink(safe);
  const classes = isLocal
    ? "text-amber-600 font-medium hover:underline decoration-amber-500/30 underline-offset-4"
    : "text-amber-600 font-medium hover:underline decoration-amber-500/30 underline-offset-4 inline-flex items-center gap-0.5";
  const externalIcon = isLocal
    ? ""
    : '<svg class="w-3 h-3 opacity-60" fill="none" stroke="currentColor" viewBox="0 0 24 24" xmlns="http://www.w3.org/2000/svg"><path d="M18 13v6a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2V8a2 2 0 0 1 2-2h6M15 3h6v6M10 14L21 3" stroke-linecap="round" stroke-linejoin="round" stroke-width="2"></path></svg>';
  return `<a href="${escapeHtml(safe)}" class="${classes}" rel="noreferrer" target="_blank"${titleAttr}>${body}${externalIcon}</a>`;
};

renderer.image = function ({ href, title, text: altText }) {
  const safe = safeHref(href);
  if (!safe) {
    return "";
  }
  const titleAttr = title ? ` title="${escapeHtml(title)}"` : "";
  if (isLocalFileLink(safe)) {
    // Files on the gateway are not public web paths. Open through the
    // authenticated viewer on demand instead of issuing an image GET.
    const label = altText || safe.split("/").at(-1) || safe;
    return `<a href="${escapeHtml(safe)}" class="markdown-file-link" rel="noreferrer"${titleAttr}>${escapeHtml(label)}</a>`;
  }
  return `<div class="my-4 overflow-hidden rounded-xl border border-gray-200 shadow-sm"><img alt="${escapeHtml(altText || "")}" class="w-full h-auto block" loading="lazy" src="${escapeHtml(safe)}"${titleAttr} /></div>`;
};

// Keep a disclosure in one rendered block, even when its body contains blank
// lines. Leave incomplete markup to the normal escaped HTML renderer.
function disclosureBounds(src: string) {
  const opening = /^ {0,3}<(details?)(?:[ \t]+(open)(?:=(?:"(?:open)?"|'(?:open)?'|open))?)?[ \t]*>/iu.exec(src);
  if (!opening) return;

  const tags = [opening[1].toLowerCase()];
  const boundary = /^ {0,3}(?:`{3,}|~{3,}|<(details?)(?=[ \t>]))|<\/(details?)[ \t]*>(?=[ \t]*$)/gimu;
  boundary.lastIndex = opening[0].length;
  for (let hit; (hit = boundary.exec(src));) {
    if (hit[1]) {
      // Bound both recursion and rescanning of deeply nested input.
      if (tags.length >= 16) return;
      tags.push(hit[1].toLowerCase());
    } else if (hit[2]) {
      // A quoted or indented example can contain its own closing tag.
      const prefix = src.slice(src.lastIndexOf("\n", hit.index - 1) + 1, hit.index);
      if (/^ {0,3}[>\t]|^ {4}/u.test(prefix)) continue;
      if (tags.pop() !== hit[2].toLowerCase()) return;
      if (!tags.length) {
        return {
          raw: src.slice(0, boundary.lastIndex),
          open: Boolean(opening[2]),
          body: src.slice(opening[0].length, hit.index)
        };
      }
    } else {
      const fence = Lexer.rules.block.gfm.fences.exec(src.slice(hit.index));
      if (fence) boundary.lastIndex = hit.index + fence[0].length;
    }
  }
}

const marked = new Marked({
  breaks: true,
  gfm: true,
  renderer,
  extensions: [{
    name: "details",
    level: "block",
    tokenizer(src) {
      const block = disclosureBounds(src);
      if (!block) return;
      const summary = /^\s*<summary[ \t]*>([\s\S]*?)<\/summary[ \t]*>/iu.exec(block.body);
      return {
        type: "details",
        raw: block.raw,
        open: block.open,
        summary: summary && this.lexer.inline(summary[1].trim()),
        tokens: this.lexer.blockTokens(block.body.slice(summary?.[0].length ?? 0))
      };
    },
    renderer(token) {
      const summary = token.summary ? `<summary>${this.parser.parseInline(token.summary)}</summary>` : "";
      return `<details${token.open ? " open" : ""}>${summary}${this.parser.parse(token.tokens ?? [])}</details>\n`;
    }
  }]
});

function sanitizeRenderedMarkdown(parsed: string) {
  const template = document.createElement("template");
  template.innerHTML = parsed;
  const walker = document.createTreeWalker(template.content, NodeFilter.SHOW_ELEMENT);
  const elements: Element[] = [];
  let current = walker.nextNode();
  while (current) {
    elements.push(current as Element);
    current = walker.nextNode();
  }

  for (const element of elements) {
    const tagName = element.tagName.toLowerCase();
    if (!markdownAllowedTags.has(tagName)) {
      element.replaceWith(document.createTextNode(element.textContent ?? ""));
      continue;
    }

    if (!element.hasAttributes()) continue;
    const tagAttributes = markdownTagAttributes.get(tagName);
    // The attribute list is live. Traverse backwards when removing entries.
    const attributes = element.attributes;
    for (let index = attributes.length - 1; index >= 0; index--) {
      const attribute = attributes[index];
      const name = attribute.name.toLowerCase();
      const value = attribute.value;
      let keep = markdownGlobalAttributes.has(name) || Boolean(tagAttributes?.has(name));

      if (name.startsWith("on") || name === "style") {
        keep = false;
      } else if ((name === "href" || name === "src") && !safeHref(value)) {
        keep = false;
      } else if (name === "target" && value !== "_blank") {
        keep = false;
      } else if (name === "type" && tagName === "button" && value !== "button") {
        keep = false;
      } else if (name === "class" && !/^[\w\s:./,[\]()%+=-]+$/u.test(value)) {
        keep = false;
      } else if (name === "d" && !/^[ACHLQSTVZMac hlqstvz0-9,.\s-]+$/u.test(value)) {
        keep = false;
      } else if (name === "rel") {
        element.setAttribute("rel", "noreferrer");
      }

      if (!keep) {
        element.removeAttribute(attribute.name);
      }
    }
  }

  // Move the allowlisted nodes directly into the view. Serializing and
  // reparsing them on each streamed update also loses the checked DOM.
  return template.content;
}

// Lex the full document so later definitions, list continuations and closing
// fences can still change earlier blocks. Compare the actual rendered HTML,
// since unchanged Markdown source need not produce the same links.
function renderedBlocks(text: string, copyLabel: string) {
  if (!text.trim()) return [];
  const tokens = marked.lexer(text, { ...marked.defaults });
  const parser = new marked.Parser(marked.defaults);
  const escapedCopyLabel = escapeHtml(copyLabel);
  return tokens.map(token =>
    parser.parse([token]).replaceAll(copyLabelMarker, () => escapedCopyLabel)
  ).filter(Boolean);
}

export function renderMarkdown(text: string, copyLabel: string) {
  const html = renderedBlocks(text, copyLabel).join("");
  return !html || typeof document === "undefined" ? html : sanitizeRenderedMarkdown(html);
}

export type MarkdownCodeBlock = {
  node: HTMLElement;
  language: string;
  text: string;
  ready: boolean;
};

// While a response streams, keep already highlighted blocks from the previous
// render of this message only. No global cache of conversation text or DOM.
export function prepareCodeBlocks(fragment: DocumentFragment | string, previous: MarkdownCodeBlock[]) {
  const blocks: MarkdownCodeBlock[] = [];
  if (typeof fragment === "string") return blocks;
  for (const node of fragment.querySelectorAll<HTMLElement>("pre > code.hljs[class*='language-']")) {
    const language = /^hljs language-(\S+)/u.exec(node.className)?.[1];
    const text = node.textContent;
    if (!language || !text || /^(?:text|txt|plaintext)$/u.test(language)) continue;
    if (language === "mermaid" && !node.closest(".mermaid-block")) continue;
    const prior = previous[blocks.length];
    if (prior?.ready && prior.language === language && prior.text === text) {
      node.replaceWith(prior.node);
      blocks.push(prior);
    } else {
      blocks.push({ node, language, text, ready: false });
    }
  }
  return blocks;
}

// Reuse the unchanged prefix of this message only. Group the initial history
// into one fragment and keep the last, usually growing block separate. Even a
// long first render then needs at most two trips through the DOM sanitizer.
export function createMarkdownView(element: HTMLElement) {
  let previous: { parts: string[]; end: ChildNode | null; code: MarkdownCodeBlock[] }[] = [];
  return (text: string, copyLabel: string) => {
    const blocks = renderedBlocks(text, copyLabel);
    let keep = 0;
    let offset = 0;
    for (const group of previous) {
      if (!group.parts.every((part, index) => part === blocks[offset + index])) break;
      offset += group.parts.length;
      keep++;
    }

    const boundary = previous[keep - 1]?.end ?? null;
    const next = previous.slice(0, keep);
    const changes = document.createDocumentFragment();
    const added = blocks.slice(offset);
    const last = added.pop();
    for (const parts of [added, last ? [last] : []]) {
      if (!parts.length) continue;
      const fragment = sanitizeRenderedMarkdown(parts.join(""));
      const code = prepareCodeBlocks(fragment, previous[next.length]?.code ?? []);
      changes.append(fragment);
      next.push({ parts, code, end: changes.lastChild ?? boundary });
    }
    if (!boundary) {
      element.replaceChildren(changes);
    } else {
      while (element.lastChild && element.lastChild !== boundary) element.lastChild.remove();
      element.append(changes);
    }
    previous = next;
    return next.flatMap(group => group.code);
  };
}
