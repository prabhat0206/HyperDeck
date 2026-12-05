import { defineConfig } from 'astro/config';

// GitHub Pages serves the project site under /HyperDeck/. Set SITE_BASE=/ for a custom domain.
export default defineConfig({
  site: process.env.SITE_URL || 'https://prabhat0206.github.io',
  base: process.env.SITE_BASE || '/HyperDeck',
  trailingSlash: 'ignore',
});
