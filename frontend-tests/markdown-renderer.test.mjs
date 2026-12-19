import assert from "node:assert/strict";
import test from "node:test";

import { isLocalFileLink, renderMarkdown, resolveLocalFileLink } from "../src/lib/markdown-renderer.ts";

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

test("renders explicit code languages with shared lowlight highlighting", () => {
  const html = renderMarkdown("```js\nconst value = 1;\n```", "Copy code");

  assert.match(html, /language-js/u);
  assert.match(html, /hljs-keyword/u);
  assert.match(html, /data-copy-label="Copy code"/u);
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
