declare global {
  namespace App {}

  /** The build this bundle was built from, injected by Vite from `SLOPPOD_BUILD` (see `vite.config.ts`); '' if unset. */
  const __SLOPPOD_BUILD__: string;

  interface Window {
    /** Mermaid's renderer, in its frame (`#lib/mermaid-frame.ts`): the SVG of a diagram. */
    renderMermaid?: (source: string, dark: boolean) => Promise<string>;
  }
}

export {};
