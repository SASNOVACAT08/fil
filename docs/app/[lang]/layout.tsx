import type { Metadata } from 'next';
import { Provider } from '@/components/provider';
import '../global.css';
import { ui } from '@/lib/layout.shared';
import { i18n } from '@/lib/i18n';
import { Inter, Space_Grotesk } from 'next/font/google';

const inter = Inter({
  subsets: ['latin'],
});

// The wordmark's typeface.
const brand = Space_Grotesk({
  subsets: ['latin'],
  weight: '700',
  variable: '--font-brand',
});

// Absolute URLs (social images) point at the deployed site, base path included.
export const metadata: Metadata = {
  metadataBase: new URL(process.env.SITE_URL ?? 'http://localhost:3000'),
};

export default async function Layout({ params, children }: LayoutProps<'/[lang]'>) {
  const { lang } = await params;
  return (
    <html lang={lang} className={`${inter.className} ${brand.variable}`} suppressHydrationWarning>
      <body className="flex flex-col min-h-screen">
        <Provider i18n={ui.provider(lang)}>{children}</Provider>
      </body>
    </html>
  );
}

export function generateStaticParams() {
  return i18n.languages.map((lang) => ({ lang }));
}
