import assert from "node:assert/strict";
import test from "node:test";

import { createMediaSource, filePreviewType, fitImageScale } from "../src/lib/file-preview.ts";

test("file previews recognize local media and Markdown extensions without treating source files as media", () => {
  for (const [path, type] of [
    ["/tmp/작업 결과.PNG", "image/png"],
    [String.raw`C:\Images\PHOTO.JpEg`, "image/jpeg"],
    ["icon.svg", "image/svg+xml"],
    ["clip.webp", "image/webp"],
    ["icon.avif", "image/avif"],
    ["sprite.gif", "image/gif"],
    ["voice.m4a", "audio/mp4"],
    ["sound.WAV", "audio/wav"],
    ["clip.webm", "video/webm"],
    ["video.mp4", "video/mp4"],
    ["README.mdx", "text/markdown"],
    ["guide.MARKDOWN", "text/markdown"],
    ["/folder.png/file", null],
    ["foo.svg.html", null],
    ["image.png.ts", null],
    ["plain", null],
    ["file.constructor", null],
    ["file.__proto__", null]
  ]) {
    assert.equal(filePreviewType(path), type, path);
  }
});

test("binary previews use a typed blob URL and release it when the preview closes", async () => {
  const content = new Blob([new Uint8Array([1, 2, 3])], { type: "application/octet-stream" });
  const source = createMediaSource({ type: "image/png", content });
  const response = await fetch(source.url);
  assert.equal(response.headers.get("content-type"), "image/png");
  assert.equal(source.size, content.size);
  assert.deepEqual(new Uint8Array(await response.arrayBuffer()), new Uint8Array([1, 2, 3]));
  assert.equal(content.type, "application/octet-stream");
  source.dispose();
  await assert.rejects(fetch(source.url));
});

test("SVG remains an encoded image, with no same-origin document URL", () => {
  const content = '<svg xmlns="http://www.w3.org/2000/svg"><text fill="#444">가</text></svg>';
  const source = createMediaSource({ type: "image/svg+xml", content });
  assert.match(source.url, /^data:image\/svg\+xml;charset=utf-8,/u);
  assert.doesNotMatch(source.url, /[<#>]/u);
  assert.equal(decodeURIComponent(source.url.split(",")[1]), content);
  assert.equal(source.size, Buffer.byteLength(content));
});

test("image fit preserves aspect ratio without upscaling or dividing by zero before decoding", () => {
  assert.equal(fitImageScale(4000, 2000, 800, 600), 0.2);
  assert.equal(fitImageScale(2000, 4000, 800, 600), 0.15);
  assert.equal(fitImageScale(16, 24, 400, 300), 1);
  assert.equal(fitImageScale(0, 0, 0, 0), 1);
});
