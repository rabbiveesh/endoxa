import { defineConfig } from 'vite';
import { svelte } from '@sveltejs/vite-plugin-svelte';

// `npm run dev` proxies the API to a running `mem serve` (default port 7316), so the UI
// hot-reloads against your real store. `npm run build` writes dist/, which the endoxa-ui
// crate embeds into the `mem` binary.
export default defineConfig({
  plugins: [svelte()],
  base: './',
  build: { outDir: process.env.ENDOXA_UI_OUT || 'dist', emptyOutDir: true, assetsInlineLimit: 0 },
  server: { proxy: { '/api': `http://127.0.0.1:${process.env.MEM_SERVE_PORT || 7316}` } },
});
