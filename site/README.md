# HyperDeck website

The site at https://hyperdeck.site/, built with [Astro](https://astro.build) and deployed to GitHub Pages by `.github/workflows/pages.yml` on every push to `main` that touches `site/` or the panel assets.

- `src/pages/index.astro`: the landing page. `src/pages/demo.astro`: the live demo.
- `src/components/PanelDemo.astro`: embeds the **real** phone panel in its preview mode. `scripts/copy-panel.mjs` copies it from `crates/hyperdeck-server/assets/www` at build time, so the demo always matches the app.
- `public/demo/sw.js`: a service worker that stands in for the agent and answers the panel's `/agent/api/*` calls with moving sample data. Nothing leaves the browser.

```sh
cd site
npm install
npm run dev      # http://localhost:4321/HyperDeck/ (the deploy builds with SITE_BASE=/ for hyperdeck.site)
npm run build    # output in dist/
```

For a custom domain, build with `SITE_URL=https://example.com SITE_BASE=/`.
