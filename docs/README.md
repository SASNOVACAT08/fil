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
