declare global {
  namespace App {}

  /** The build this bundle was built from, injected by Vite from `SLOPPOD_BUILD` (see `vite.config.ts`); '' if unset. */
  const __SLOPPOD_BUILD__: string;

  interface Window {
    /** Reloading the page once for code this build lacks on a replica of another (`src/app.html`). */
    missingCode?: { failed: (error: unknown) => boolean; reload: (url?: string) => boolean };
    /** Mermaid's renderer, in its frame (`#lib/mermaid-frame.ts`): the SVG of a diagram. */
    renderMermaid?: (source: string, dark: boolean) => Promise<string>;
  }
}

export {};
