import type { BaseLayoutProps } from 'fumadocs-ui/layouts/shared';
import { defineI18nUI } from 'fumadocs-ui/i18n';
import { appName } from './shared';
import { i18n, prefix } from './i18n';
import { fr } from './fr';

/** Interface labels: Fumadocs speaks English by default, so only French needs them. */
export const ui = defineI18nUI(i18n, {
  en: { displayName: 'English' },
  fr: { displayName: 'Français', ...fr },
});

export function baseOptions(lang: string): BaseLayoutProps {
  return {
    i18n: true,
    nav: {
      url: prefix(lang) || '/',
      title: (
        <span className="flex items-center gap-2">
          <svg viewBox="0 0 64 64" className="size-6" aria-hidden>
            <defs><linearGradient id="fil-g" x1="0" y1="0" x2="1" y2="1"><stop offset="0" stopColor="#8D97EC" /><stop offset="1" stopColor="#5560C4" /></linearGradient></defs><path d="M32 0C56 0 64 8 64 32S56 64 32 64 0 56 0 32 8 0 32 0Z" fill="url(#fil-g)" /><path d="M5 46C17.65 46 28 40 28 30.32C28 22.48 24 18 21 18C18 18 14 22.48 14 30.32C14 40 22.1 46 32 46C41.9 46 50 40 50 30.32C50 22.48 46 18 43 18C40 18 36 22.48 36 30.32C36 40 46.35 46 59 46" fill="none" stroke="#fff" strokeWidth="6" strokeLinecap="round" />
          </svg>
          <span className="font-(family-name:--font-brand) text-lg font-bold tracking-[-0.04em]">{appName}</span>
        </span>
      ),
    },
  };
}
