import { createGetUrl } from 'fumadocs-core/source';

export const appName = 'fil';
export const docsRoute = '/docs';
export const docsImageRoute = '/og/docs';


const getImageUrl = createGetUrl(docsImageRoute);

/** `/og/docs/<lang>/<slugs>/image.png`: one image per page and language. */
export function getPageImageUrl(page: { slugs: string[]; locale?: string }) {
  const segments = [page.locale ?? 'en', ...page.slugs, 'image.png'];

  return { segments, url: getImageUrl(segments) };
}
