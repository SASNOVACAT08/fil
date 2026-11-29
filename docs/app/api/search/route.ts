import { source } from '@/lib/source';
import { createFromSource } from 'fumadocs-core/search/server';

// The whole index is served once and searched in the browser: it works on a static host too.
export const revalidate = false;
export const { staticGET: GET } = createFromSource(source);
