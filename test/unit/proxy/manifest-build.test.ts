import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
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

  async function build() {
    const builder = new ServerComponentBuilder(root)
    builder.setViteBuilder(castMock({}))
    scanDirectory(path.join(root, 'src'), builder)
    await builder.buildServerComponents()
  }

  async function buildManifest(): Promise<unknown> {
    await build()
    return JSON.parse(fs.readFileSync(path.join(root, manifestFile), 'utf-8'))
  }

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
