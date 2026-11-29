import { createMDX } from 'fumadocs-mdx/next';

const withMDX = createMDX();

// `npm run build:pages` (STATIC_EXPORT=1) writes a static site to out/ for GitHub Pages,
// served under BASE_PATH (e.g. /fil). A static host runs no proxy and no rewrites:
// build:pages copies files to the URLs they would have served.
const exporting = process.env.STATIC_EXPORT === '1';
const basePath = process.env.BASE_PATH ?? '';

/** @type {import('next').NextConfig} */
const config = {
  reactStrictMode: true,
  basePath,
  env: { NEXT_PUBLIC_BASE_PATH: basePath },
  ...(exporting
    ? { output: 'export', trailingSlash: true, images: { unoptimized: true } }
    : {
        async rewrites() {
          return [
            {
              source: '/docs/:path*.md',
              destination: '/llms.mdx/docs/:path*.md',
            },
            {
              source: '/docs/:path*.txt',
              destination: '/llms.mdx/docs/:path*.txt',
            },
            {
              source: '/fr/docs/:path*.md',
              destination: '/llms.mdx/fr/docs/:path*.md',
            },
          ];
        },
      }),
};

export default withMDX(config);
