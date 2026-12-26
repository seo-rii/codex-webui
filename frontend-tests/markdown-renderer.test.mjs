import assert from "node:assert/strict";
import test from "node:test";

import { isLocalFileLink, prepareCodeBlocks, renderMarkdown, resolveLocalFileLink } from "../src/lib/markdown-renderer.ts";

test("local images use the file viewer while remote Markdown images stay embedded", () => {
  const html = renderMarkdown("![Diagram](/tmp/one%20two.png) ![Icon](./icon.svg) ![Remote](https://example.org/logo.png)", "Copy");
  assert.match(html, /href="\/tmp\/one%20two.png"/u);
  assert.match(html, /href="\.\/icon.svg"/u);
  assert.doesNotMatch(html, /src="\/tmp/u);
  assert.match(html, /src="https:\/\/example.org\/logo.png"/u);
  assert.equal(isLocalFileLink("//example.org/image.png"), false);
  assert.equal(isLocalFileLink("../assets/icon.png"), true);
  assert.equal(resolveLocalFileLink("/tmp/%23%ED%95%9C%20%2520.png?size=2#L1", "/etc"), "/tmp/#한 %20.png");
  assert.equal(resolveLocalFileLink("./100%.svg:42:1", "/tmp/docs/"), "/tmp/docs/100%.svg");
  assert.equal(resolveLocalFileLink("/C:/Project/a.png", ""), "C:/Project/a.png");
});

test("relative media in a Markdown document resolves locally and linked images keep the outer destination", () => {
  const html = renderMarkdown("![Logo](assets/logo.png) [Photo](photo.jpg) [![Label](thumb.svg)](guide.md)", "Copy");
  assert.equal((html.match(/<a /gu) ?? []).length, 3);
  assert.match(html, /href="assets\/logo.png"/u);
  assert.doesNotMatch(html, /src="assets|href="thumb/u);
  assert.match(html, /href="guide.md"[^>]*>Label<\/a>/u);
  assert.equal(resolveLocalFileLink("assets/logo.png", "/repo/docs/"), "/repo/docs/assets/logo.png");
  for (const path of ["assets/logo.png", "photo.jpg", "guide.md", "한글.md", "Makefile"]) {
    assert.equal(isLocalFileLink(path), true);
  }
  for (const url of ["", "#section", "?query", "https://host/img", "//host/file.png", "mailto:me@example.org", "data:text/plain,test"]) {
    assert.equal(isLocalFileLink(url), false);
  }
});

test("labelled fences are readable and copyable before syntax highlighting loads", () => {
  const html = renderMarkdown('~~~JS\nconst value = "<strong>";\n~~~', 'Copy "code"');

  assert.match(html, /language-js/u);
  assert.match(html, /const value = &quot;&lt;strong&gt;&quot;;/u);
  assert.doesNotMatch(html, /hljs-keyword|<strong>/u);
  assert.match(html, /data-copy-label="Copy &quot;code&quot;"/u);
});

test("Mermaid waits for the matching fence while keeping the escaped source copyable", () => {
  const partial = "````Mermaid\nflowchart LR\n A --> B";
  for (const suffix of ["", "\n```", "\n~~~~", " ````"]) {
    assert.doesNotMatch(renderMarkdown(partial + suffix, "Copy"), /mermaid-block/u);
  }
  for (const source of [partial + "\n````", "~~~mermaid\nA --> B\n~~~~ "]) {
    const html = renderMarkdown(source, "Copy");
    assert.match(html, /code-block mermaid-block/u);
    assert.match(html, /language-mermaid/u);
    assert.match(html, /A --&gt; B/u);
    assert.match(html, /data-copy-code/u);
  }
  assert.doesNotMatch(renderMarkdown("~~~mermaid-extra\nx\n~~~", "Copy"), /mermaid-block/u);
});

function codeNode(language, textContent) {
  return {
    className: `hljs language-${language}`,
    textContent,
    replaceWith(node) { this.replacedBy = node; },
    replaceChildren(fragment) { this.highlighted = fragment; },
    ownerDocument: {
      createDocumentFragment() {
        return {
          ownerDocument: this,
          children: [],
          append(child) { this.children.push(child); },
          get textContent() {
            return this.children.map((child) => typeof child === "string" ? child : child.textContent).join("");
          }
        };
      },
      createElement(tag) {
        assert.equal(tag, "span");
        return this.createDocumentFragment();
      }
    }
  };
}

test("deferred highlighting preserves literal code and reuses completed blocks across streamed updates", async () => {
  const { highlightCodeBlocks } = await import("../src/lib/markdown-highlighter.ts");
  const text = 'const value = "<strong>&</strong>";';
  const node = codeNode("js", text);
  const original = prepareCodeBlocks({ querySelectorAll: () => [node] }, []);
  highlightCodeBlocks(original);
  assert.equal(node.highlighted.children[0].className, "hljs-keyword");
  assert.equal(node.highlighted.textContent, text);
  const same = codeNode("js", text);
  const next = prepareCodeBlocks({ querySelectorAll: () => [same] }, original);
  assert.equal(same.replacedBy, node);
  assert.equal(next[0].ready, true);

  for (const changed of [codeNode("ts", text), codeNode("js", text + " // update")]) {
    const updated = prepareCodeBlocks({ querySelectorAll: () => [changed] }, next);
    assert.equal(changed.replacedBy, undefined);
    assert.equal(updated[0].ready, false);
  }
});

test("plain or unknown code and failures keep their source without blocking other blocks", async () => {
  const { highlightCodeBlocks } = await import("../src/lib/markdown-highlighter.ts");
  const plain = codeNode("text", "plain");
  const unknown = codeNode("unrecognised-lang", "???");
  const failed = codeNode("js", "const broken = true;");
  failed.ownerDocument.createElement = () => { throw new Error("DOM error"); };
  const valid = codeNode("js", "const value = 1;");
  const blocks = prepareCodeBlocks({ querySelectorAll: () => [plain, unknown, failed, valid] }, []);
  assert.equal(blocks.length, 3);
  highlightCodeBlocks(blocks);
  assert.equal(unknown.highlighted, undefined);
  assert.equal(failed.highlighted, undefined);
  assert.equal(valid.highlighted.textContent, valid.textContent);
});

test("renders unlabelled code without expensive automatic language detection", () => {
  const html = renderMarkdown("```\nconst value = 1;\n```", "Copy code");

  assert.match(html, /<code class="hljs">const value = 1;/u);
  assert.doesNotMatch(html, /hljs-keyword/u);
});

test("escapes raw html and blocks unsafe links", () => {
  const html = renderMarkdown('<script>alert("x")</script>\n\n[unsafe](javascript:alert(1))', "Copy code");

  assert.doesNotMatch(html, /<script>/u);
  assert.doesNotMatch(html, /href="javascript:/u);
  assert.match(html, /&lt;script&gt;/u);
});

test("disclosures render inline summaries and Markdown bodies with document references", () => {
  const html = renderMarkdown([
    "Before",
    "<details open>",
    "<summary>**Notes** and `code`</summary>",
    "",
    "- Read [this][doc]",
    "- *Then* check",
    "",
    "~~~mermaid",
    "flowchart LR",
    "A --> B",
    "~~~",
    "</details>",
    "After",
    "",
    "[doc]: ./README.md"
  ].join("\n"), "Copy");
  assert.match(html, /<p>Before<\/p>\s*<details open><summary><strong>Notes<\/strong> and <code>code<\/code><\/summary>/u);
  assert.match(html, /<li>Read <a href="\.\/README\.md"/u);
  assert.match(html, /<li><em>Then<\/em> check<\/li>/u);
  assert.match(html, /language-mermaid">flowchart LR\nA --&gt; B<\/code>/u);
  assert.match(html, /<\/details>\s*<p>After<\/p>/u);
});

test("compact and nested disclosures keep literal closing tags in code fences", () => {
  const source = [
    "<details><summary>Outer</summary>",
    "<detail><summary>Inner</summary>**Body**</detail>",
    "",
    "```html",
    "</details>",
    "```",
    "</details>"
  ].join("\n");
  const html = renderMarkdown(source, "Copy");
  assert.match(html, /<details><summary>Outer<\/summary>\s*<details><summary>Inner<\/summary><p><strong>Body<\/strong><\/p>\s*<\/details>/u);
  assert.match(html, /language-html">&lt;\/details&gt;<\/code>/u);
  assert.equal(html.match(/<\/details>/gu)?.length, 2);
  const literal = renderMarkdown("~~~html\n" + source + "\n~~~", "Copy");
  assert.doesNotMatch(literal, /<details|<summary/u);
});

test("indented code and quotes cannot close a disclosure early", () => {
  const html = renderMarkdown("<details>\n    </details>\n\n> </details>\n\nTail\n</details>", "Copy");
  assert.equal(html.match(/&lt;\/details&gt;/gu)?.length, 2);
  assert.match(html, /<p>Tail<\/p>\s*<\/details>\s*$/u);
});

test("only complete disclosures produce HTML and raw tags and attributes stay inert", () => {
  const partial = "<details><summary><img src=x onerror=alert(1)></summary>\n[bad](javascript:alert(1))";
  assert.doesNotMatch(renderMarkdown(partial, "Copy"), /<details|<summary|<img/u);
  const html = renderMarkdown(partial + "\n</details>", "Copy");
  assert.match(html, /<details><summary>.*&lt;img/u);
  assert.doesNotMatch(html, /<img|href="javascript:/u);
  const attrs = renderMarkdown('<details ontoggle="alert(1)"><summary style="color:red">Title</summary>Text</details>', "Copy");
  assert.doesNotMatch(attrs, /<(?:details|summary)[^>]*(?:ontoggle|style)/u);
});

test("late reference definitions update earlier paragraphs, table cells and list items together", () => {
  const body = [
    "See [the guide][doc].",
    "| File | Status |\n| --- | --- |\n| [readme][doc] | pending |",
    "- **Open** [this file][doc]\n- Unrelated text"
  ].join("\n\n");
  const initial = renderMarkdown(body, "Copy");
  assert.doesNotMatch(initial, /<a /u);
  assert.match(initial, /<td>\[readme\]\[doc\]<\/td>/u);
  const resolved = renderMarkdown(body + "\n\n[doc]: ./README.md", "Copy");
  assert.equal(resolved.match(/href="\.\/README\.md"/gu)?.length, 3);
  assert.match(resolved, /<li><strong>Open<\/strong> <a /u);
  const unsafe = renderMarkdown(body + "\n\n[doc]: javascript:alert(1)", "Copy");
  assert.doesNotMatch(unsafe, /href=|javascript:/u);
});

test("a fence keeps apparent reference definitions and raw HTML literal until it closes", () => {
  const open = "[manual][doc]\n\n~~~js\n[doc]: ./wrong.md\n<script>bad()</script>";
  const partial = renderMarkdown(open, "Copy");
  assert.doesNotMatch(partial, /href=|<script>/u);
  assert.match(partial, /&lt;script&gt;bad\(\)&lt;\/script&gt;/u);
  const complete = renderMarkdown(open + "\n~~~\n\n[doc]: ./right.md", "Copy");
  assert.match(complete, /href="\.\/right\.md"/u);
  assert.doesNotMatch(complete, /href="\.\/wrong\.md"|<script>/u);
});
