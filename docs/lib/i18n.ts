import { defineI18n } from 'fumadocs-core/i18n';

// English is the default and has no URL prefix; French lives under /fr.
// A page is translated by a sibling file: `page.mdx` (en) and `page.fr.mdx`.
export const i18n = defineI18n({
  defaultLanguage: 'en',
  languages: ['en', 'fr'],
  hideLocale: 'default-locale',
  parser: 'dot',
});

/** The URL prefix of a language: none for the default one. */
export function prefix(lang: string): string {
  return lang === i18n.defaultLanguage ? '' : `/${lang}`;
}
