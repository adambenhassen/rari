import process from 'node:process'
import { defineConfig, devices } from '@playwright/test'
import { getRariLogPath } from './test/e2e/shared/helpers'

function env(name: string): string | undefined {
  const value = process.env[name]
  return typeof value === 'string' && value !== '' ? value : undefined
}

const port = env('PORT') ?? '3000'
const echoPort = env('FETCH_CACHE_ECHO_PORT') ?? String(Number(port) + 1)
if (Number(echoPort) === Number(port)) {
  throw new Error('FETCH_CACHE_ECHO_PORT must differ from PORT')
}
const baseURL = env('BASE_URL') ?? `http://localhost:${port}`
const isCI = env('CI') != null

export default defineConfig({
  testDir: './test/e2e',
  fullyParallel: true,
  forbidOnly: isCI,
  retries: isCI ? 2 : 0,
  workers: (() => {
    const parsed = Number(env('E2E_WORKERS'))
    return Number.isFinite(parsed) && parsed > 0 ? parsed : 1
  })(),
  reporter: isCI ? 'github' : 'html',

  use: {
    baseURL,
    trace: 'on-first-retry',
    screenshot: 'only-on-failure',
    video: 'retain-on-failure',
  },

  webServer: [
    {
      command: 'node test/fixtures/fetch-cache-echo-server.mjs',
      url: `http://localhost:${echoPort}/health`,
      reuseExistingServer: env('E2E_REUSE_SERVER') === '1',
      timeout: 120000,
      env: { FETCH_CACHE_ECHO_PORT: echoPort },
    },
    {
      command: `pnpm --filter rari build && pnpm --filter @test/app build && pnpm --filter @test/app start > "${getRariLogPath()}" 2>&1`,
      url: `http://localhost:${port}`,
      // Reusing a running server after `pnpm build` serves stale SSR HTML with outdated
      // asset hashes (client JS 404s). Set E2E_REUSE_SERVER=1 to opt in locally.
      reuseExistingServer: env('E2E_REUSE_SERVER') === '1',
      timeout: 120000,
      env: {
        NODE_ENV: 'production',
        RARI_ORIGIN: new URL(baseURL).origin,
        RUST_LOG: 'debug',
        MALLOC_CONF: 'prof:true,prof_active:true',
        RARI_PROFILING_TOKEN: 'e2e-profiling-token',
        FETCH_CACHE_ECHO_PORT: echoPort,
      },
    },
  ],

  projects: [
    {
      name: 'Mobile Chrome',
      testIgnore: ['**/cache-logs.spec.ts', '**/runtime-rebuild-proxy.spec.ts'],
      use: {
        ...devices['Pixel 5'],
        launchOptions: {
          slowMo: (() => {
            const value = env('SLOW_MO')
            if (value == null) return 0
            const parsed = Number(value)
            return Number.isFinite(parsed) ? parsed : 0
          })(),
        },
      },
    },
    {
      name: 'Desktop Chrome',
      use: {
        ...devices['Desktop Chrome'],
      },
    },
  ],
})
