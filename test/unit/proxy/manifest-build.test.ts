import type { ServerBuildOptions } from '@rari/vite/server/build'
import type { Plugin } from 'vite-plus'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { rari } from '@rari/vite'
import { scanDirectory, ServerComponentBuilder } from '@rari/vite/server/build'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vite-plus/test'
import { castMock } from '../../helpers/mock-cast'

vi.mock('@rari/vite/server/rsc-vite-build', () => ({
  rscBundlePathForComponent: (rscDir: string, componentId: string) => `${rscDir}/${componentId}.js`,
  buildRscEntriesWithViteEnvironment: vi.fn(
    async (options: { readonly entries: ReadonlyArray<{ readonly componentId: string }> }) => {
      await Promise.resolve()
      return {
        outputs: new Map(
          options.entries.map(entry => [
            entry.componentId,
            { code: 'export default {}', cssAssetSources: [] },
          ]),
        ),
        extraFiles: [],
      }
    },
  ),
  getOrCreateViteEmitBuilder: vi.fn(async () => {
    await Promise.resolve()
    return {}
  }),
  buildSsrEntriesWithViteEnvironment: vi.fn(
    async (options: { readonly entries: ReadonlyArray<{ readonly entryName: string }> }) => {
      await Promise.resolve()
      return {
        outputs: new Map(options.entries.map(entry => [entry.entryName, { code: '' }])),
        extraFiles: [],
      }
    },
  ),
  clearViteEmitBuilder: vi.fn(),
}))

describe('proxy manifest from a server build', () => {
  const manifestFile = 'dist/server/proxy.json'
  let root: string

  beforeEach(() => {
    root = fs.mkdtempSync(path.join(os.tmpdir(), 'rari-proxy-manifest-'))
  })

  afterEach(() => {
    fs.rmSync(root, { recursive: true, force: true })
  })

  function write(file: string, code: string) {
    fs.mkdirSync(path.dirname(path.join(root, file)), { recursive: true })
    fs.writeFileSync(path.join(root, file), code)
  }

  async function build(options?: ServerBuildOptions) {
    const builder = new ServerComponentBuilder(root, options)
    builder.setViteBuilder(castMock({}))
    scanDirectory(path.join(root, 'src'), builder)
    await builder.buildServerComponents()
  }

  function readManifest(): unknown {
    return JSON.parse(fs.readFileSync(path.join(root, manifestFile), 'utf-8'))
  }

  async function buildManifest(options?: ServerBuildOptions): Promise<unknown> {
    await build(options)
    return readManifest()
  }

  const blockByHeader = `export function proxy(request) {
    if (!request.headers.get('authorization')) return new Response(null, { status: 403 })
  }`

  it.each([
    ['src/auth/proxy.ts', { srcDir: 'src/auth' }],
    ['middleware/proxy.ts', { srcDir: 'middleware' }],
    ['src/guard.ts', { proxyFileName: 'guard' }],
    ['src/proxy.mts', {}],
  ])('builds the configured entry %s', async (file, proxy) => {
    write('src/app/page.tsx', `export default function Page() { return null }`)
    write(file, blockByHeader)

    const manifest = await buildManifest({ proxy })

    expect(manifest).toMatchObject({ proxyFile: file, requiresRuntime: true })
    const { bundlePath } = castMock<{ readonly bundlePath: string }>(manifest)
    expect(fs.existsSync(path.join(root, 'dist', bundlePath))).toBe(true)
  })

  it('ignores src/proxy when another directory is configured', async () => {
    write('src/proxy.ts', `export function proxy() {}`)
    write('src/auth/proxy.ts', blockByHeader)

    expect(await buildManifest({ proxy: { srcDir: 'src/auth' } })).toMatchObject({
      proxyFile: 'src/auth/proxy.ts',
    })
  })

  it.each(['src/auth', 'middleware'])('builds the proxy in %s through rari()', async srcDir => {
    write(`${srcDir}/proxy.ts`, blockByHeader)
    const plugin = rari({ proxy: { srcDir } }).find(
      entry => (entry as Plugin).name === 'rari-server-build',
    )
    const hooks = castMock<{
      configResolved: (config: unknown) => void
      buildStart: () => void
      buildApp: (viteBuilder: unknown) => Promise<void>
    }>(plugin)
    const environment = { isBuilt: true, init: async () => {} }

    hooks.configResolved({ root, mode: 'production', build: { outDir: 'dist' }, resolve: {} })
    hooks.buildStart()
    await hooks.buildApp({
      environments: { client: environment, rsc: environment, ssr: environment },
    })

    expect(readManifest()).toMatchObject({
      proxyFile: `${srcDir}/proxy.ts`,
      requiresRuntime: true,
    })
  })

  it.each([
    ['wrapped', `export const proxy = withAuth(() => new Response(null, { status: 403 }))`],
    ['re-exported', `export { proxy } from './auth'`],
  ])('requires the runtime for a %s proxy', async (_, code) => {
    write('src/proxy.ts', code)

    const manifest = await buildManifest()

    expect(manifest).toMatchObject({ proxyFile: 'src/proxy.ts', requiresRuntime: true, rules: [] })
    expect(manifest).toHaveProperty('bundlePath')
  })

  it('emits no manifest for a nested helper named proxy', async () => {
    write(
      'src/lib/proxy.ts',
      `export default function offline() { return new Response('Offline', { status: 503 }) }`,
    )

    await build()

    expect(fs.existsSync(path.join(root, manifestFile))).toBe(false)
  })

  it('prefers src/proxy over another file of that name', async () => {
    write('src/lib/proxy.ts', `export function createClient() { return {} }`)
    write('src/proxy.ts', `export { proxy } from './auth'`)

    expect(await buildManifest()).toMatchObject({ proxyFile: 'src/proxy.ts' })
  })
})
