import { fileURLToPath } from 'node:url';
import tailwindcss from '@tailwindcss/vite';
import { defineConfig } from 'vite';

// The viewers' page (`src/viewers`), built apart from the UI: the runtime serves it on files hosts, never on the UI's
// origin (ADR 34, 2026-12-24), from `/_sloppod/viewers/`.
export default defineConfig({
  root: fileURLToPath(new URL('./src/viewers', import.meta.url)),
  base: '/_sloppod/viewers/',
  // The UI's tsconfig extends SvelteKit's generated one, which this build doesn't make.
  tsconfig: fileURLToPath(new URL('./src/viewers/tsconfig.json', import.meta.url)),
  publicDir: false,
  plugins: [tailwindcss()],
  worker: { format: 'es' },
  build: {
    outDir: fileURLToPath(new URL('./build-viewers', import.meta.url)),
    emptyOutDir: true,
    assetsDir: 'assets',
    chunkSizeWarningLimit: 1024,
  },
});
