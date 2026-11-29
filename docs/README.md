# fil documentation

The documentation site, built with [Fumadocs](https://fumadocs.dev) on Next.js, in English and French.

```bash
npm install
npm run dev        # http://localhost:3000 (English), http://localhost:3000/fr (French)
npm run build      # checks that every page builds
```

- Pages are MDX files in `content/docs/`: `page.mdx` in English (the default language, no URL prefix) and `page.fr.mdx` in French (under `/fr`). Menu order lives in `meta.json` (and `meta.fr.json`).
- `lib/i18n.ts` sets the languages; `lib/fr.ts` translates the interface labels into French.
- `app/[lang]/(home)/page.tsx` is the home page (both languages), `lib/layout.shared.tsx` the logo and top bar.
- `/llms.txt` and `/llms-full.txt` serve the whole documentation as text, for agents.

## GitHub Pages

`.github/workflows/docs.yml` publishes the site on every push to `main` that touches `docs/`. It runs:

```bash
BASE_PATH=/fil SITE_URL=https://<user>.github.io/fil npm run build:pages   # static site in out/
```

A static host has no server, so `build:pages` does what the proxy and rewrites do in `npm run start`: it copies the English pages to the root and the Markdown versions next to the pages (`/docs/quickstart.md`). Search runs in the browser from a prebuilt index (`/api/search`). Not available on Pages: Markdown served at a page's own URL when an agent sends `Accept: text/markdown`.

One-time setup on GitHub: **Settings → Pages → Source: GitHub Actions**.
