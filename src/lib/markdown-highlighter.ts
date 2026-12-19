import { common, createLowlight } from "lowlight";

import type { MarkdownCodeBlock } from "./markdown-renderer";

const lowlight = createLowlight(common);
type Token = ReturnType<typeof lowlight.highlight>["children"][number];

// Lowlight emits a tree of text and styled spans. Build only those two node
// types so source text is never interpreted as HTML or parsed a second time.
function appendTokens(parent: DocumentFragment | HTMLSpanElement, tokens: Token[]) {
  for (const token of tokens) {
    if (token.type === "text") {
      parent.append(token.value);
    } else if (token.type === "element" && token.tagName === "span") {
      const span = parent.ownerDocument.createElement("span");
      const classes = token.properties.className;
      if (Array.isArray(classes)) span.className = classes.join(" ");
      appendTokens(span, token.children);
      parent.append(span);
    }
  }
}

export function highlightCodeBlocks(blocks: MarkdownCodeBlock[]) {
  for (const block of blocks) {
    if (block.ready) continue;
    block.ready = true;
    const { node, language, text } = block;
    try {
      if (!lowlight.registered(language)) continue;
      const fragment = node.ownerDocument.createDocumentFragment();
      appendTokens(fragment, lowlight.highlight(language, text).children);
      if (fragment.textContent === text) node.replaceChildren(fragment);
    } catch {
      // Keep the original escaped, copyable code if this grammar fails.
    }
  }
}
