import path from 'node:path'
import stylex from '@stylexjs/unplugin'
import tailwindcss from '@tailwindcss/vite'
import { rari } from 'rari/vite'
import { defineConfig } from 'vite'

export default defineConfig({
  plugins: [
    stylex.vite(),
    rari({
      cacheControl: {
        routes: {
          '/p': 'private, max-age=3600',
          '/p-streaming': 'private, max-age=3600',
          '/proxy-p': 'public, max-age=60',
          '/headers-test': 'no-store',
          '/use-cache-revalidate': 'no-store',
          '/server-response': 'public, max-age=60',
          '/server-response-metadata': 'public, max-age=60',
          '/server-response-metadata-streaming': 'public, max-age=60',
          '/server-response-fallback/*': 'public, max-age=60',
          '/server-response-streaming': 'public, max-age=60',
          // Keep prewarmed fixtures fresh while isolated server tests run.
          '/get-data-props/private-fallback': 'private, max-age=3600',
          '/get-data-props/private-warmup-fallback': 'private, max-age=3600',
          '/get-data-props/max-age-only': 'max-age=3600',
          '/get-data-props/*': 'public, max-age=3600',
          '/get-data-static': 'public, max-age=60',
          '/runtime-health-blocker': 'no-store',
          '/stale-render/source': 'no-store',
          '/stale-render/failure': 'no-store',
        },
      },
      experimental: {
        useCache: true,
        useCacheRemote: {
          handler: 'test',
        },
      },
    }),
    tailwindcss(),
  ],
  resolve: {
    alias: {
      '@': path.resolve(import.meta.dirname, 'src'),
    },
  },
})
