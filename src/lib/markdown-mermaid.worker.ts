import { render } from "mermaid";

export type Diagram = { svg: string; width: number; diagramType: string };

self.onmessage = async ({ data }: MessageEvent<{ text: string; dark: boolean }>) => {
  try {
    const { svg, width, diagramType } = await render("diagram", data.text, {
      config: {
        theme: data.dark ? "dark" : "default",
        securityLevel: "stricter",
        imageLabels: false,
        limits: { maxEdges: 500, maxNodes: 500 }
      }
    });
    self.postMessage({ svg, width, diagramType } satisfies Diagram);
  } catch {
    // Incomplete, unsupported or oversized diagrams stay readable as code.
    self.postMessage(null);
  }
};
