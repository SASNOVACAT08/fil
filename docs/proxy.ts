import type { NextFetchEvent, NextRequest } from 'next/server';
import { NextResponse } from 'next/server';
import { isMarkdownPreferred, rewritePath } from 'fumadocs-core/negotiation';
import { createI18nMiddleware } from 'fumadocs-core/i18n/middleware';
import { i18n } from '@/lib/i18n';

// A client that prefers Markdown (an agent) gets the page as Markdown at the same URL.
const negotiations = ['', '/fr'].map((p) => rewritePath(`${p}/docs{/*path}`, `/llms.mdx${p}/docs{/*path}.md`).rewrite);
const languages = createI18nMiddleware(i18n);

export default function proxy(request: NextRequest, event: NextFetchEvent) {
  const { pathname } = request.nextUrl;
  if (isMarkdownPreferred(request) && !/\.(md|txt)$/.test(pathname)) {
    for (const rewrite of negotiations) {
      const result = rewrite(pathname);
      if (result) {
        return NextResponse.rewrite(new URL(result, request.nextUrl), {
          // this URL has two representations, selected by `Accept`
          headers: { Vary: 'Accept' },
        });
      }
    }
  }
  return languages(request, event);
}

export const config = {
  // Pages only: API routes, Next's files, llms.* and images keep their own paths.
  matcher: ['/((?!api|_next|llms|og/|.*\\.(?:svg|png|ico|md|txt)$).*)'],
};
