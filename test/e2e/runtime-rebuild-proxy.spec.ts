import type { APIRequestContext } from '@playwright/test'
import { spawn } from 'node:child_process'
import { cp, mkdtemp, readFile, rm, symlink, writeFile } from 'node:fs/promises'
import { createServer } from 'node:http'
import { tmpdir } from 'node:os'
import { join, resolve as resolvePath } from 'node:path'
import process from 'node:process'
import { expect, test } from '@playwright/test'
import { getBinaryPath } from '../../packages/rari/src/cli/platform'
import { close, listen } from './shared/test-server'

// Long enough to prepare a rebuilt slot on a debug build.
const POOL_TIMEOUT_MS = 8000
// Outlasts the pool timeout and the 1 s heal probe that follows it.
const HOLD_MS = POOL_TIMEOUT_MS + 3000

/** A server of its own, on a copy of the fixture build that the test may break. */
async function startServer({
  prepare,
  env = {},
}: Readonly<{
  prepare?: (dist: string) => Promise<void>
  env?: Readonly<Record<string, string>>
}> = {}) {
  const fixture = resolvePath(import.meta.dirname, '../fixtures/app')
  const app = await mkdtemp(join(tmpdir(), 'rari-rebuild-'))
  await cp(join(fixture, 'dist'), join(app, 'dist'), { recursive: true })
  await symlink(join(fixture, 'node_modules'), join(app, 'node_modules'))
  await prepare?.(join(app, 'dist'))

  const reservation = createServer()
  const port = await listen(reservation)
  await close(reservation)

  const origin = `http://127.0.0.1:${port}`
  const child = spawn(
    getBinaryPath(),
    ['--mode', 'production', '--host', '127.0.0.1', '--port', String(port)],
    {
      cwd: app,
      env: {
        ...process.env,
        NODE_ENV: 'production',
        RARI_ORIGIN: origin,
        RARI_JS_POOL_SIZE: '1',
        RARI_JS_POOL_TIMEOUT_MS: String(POOL_TIMEOUT_MS),
        RUST_LOG: 'info',
        ...env,
      },
      stdio: ['ignore', 'pipe', 'pipe'],
    },
  )
  let logs = ''
  let stopped = false
  child.stdout.on('data', chunk => {
    logs += String(chunk)
  })
  child.stderr.on('data', chunk => {
    logs += String(chunk)
  })
  const exited = new Promise<void>(resolve => {
    child.once('exit', () => {
      stopped = true
      resolve()
    })
    child.once('error', error => {
      stopped = true
      logs += String(error)
      resolve()
    })
  })
  const stop = async () => {
    child.kill('SIGTERM')
    await exited
    await rm(app, { recursive: true, force: true })
  }

  try {
    await expect
      .poll(
        async () => {
          try {
            return stopped || (await fetch(`${origin}/_rari/health`)).ok
          } catch {
            return false
          }
        },
        { timeout: 30_000 },
      )
      .toBe(true)
    expect(stopped).toBe(false)
  } catch (error) {
    await stop()
    throw new Error(`rari did not start: ${logs}`, { cause: error })
  }

  return { app, origin, stop, logs: () => logs }
}

async function getOld(request: APIRequestContext, origin: string, holdMs = 0) {
  const response = await request.get(`${origin}/old`, {
    headers: { 'x-proxy-hold-ms': String(holdMs) },
    maxRedirects: 0,
  })
  return { status: response.status(), location: response.headers().location }
}

const REDIRECT = { status: 307, location: expect.stringMatching(/\/new$/) }

type Server = Readonly<Awaited<ReturnType<typeof startServer>>>

async function bundleOf(server: Server, idPrefix: string) {
  const components = await componentsOf(server)
  const path = components.find(([id]) => id.startsWith(idPrefix))?.[1].bundlePath ?? ''
  expect(path, idPrefix).not.toBe('')
  return path
}

let renders = 0

/** A page with a client component, on a URL of its own so that no cache answers. */
async function getAbout(request: APIRequestContext, server: Server) {
  renders += 1
  const run = `uncached-${String(renders).padStart(4, '0')}`
  const response = await request.get(`${server.origin}/about?run=${run}`)
  expect(response.headers()['x-cache'], server.logs()).not.toBe('HIT')
  return { status: response.status(), body: (await response.text()).replaceAll(run, '') }
}

type Manifest = Readonly<{
  components: Readonly<Record<string, Readonly<{ bundlePath: string }>>>
}>

function isManifest(value: unknown): value is Manifest {
  return typeof value === 'object' && value != null && 'components' in value
}

async function componentsOf(server: Server) {
  const source = await readFile(join(server.app, 'dist/server/manifest.json'), 'utf8')
  const manifest: unknown = JSON.parse(source)
  if (!isManifest(manifest)) throw new Error('No components in the server manifest')
  return Object.entries(manifest.components)
}

async function runServerAction(request: APIRequestContext, server: Server) {
  const components = await componentsOf(server)
  const actions = components.find(([id]) => id.startsWith('components/todo/actions'))?.[0] ?? ''
  expect(actions).not.toBe('')
  const response = await request.post(`${server.origin}/actions`, {
    headers: {
      'Content-Type': 'text/plain;charset=UTF-8',
      'rsc-action-id': `${actions}#resetTodos`,
      'Origin': server.origin,
    },
    data: '[]',
  })
  return { status: response.status(), body: await response.text() }
}

const RESET = { status: 200, body: expect.stringContaining('Test Server Actions') }

/** Removes a file the slot is loaded from, forces a rebuild, then puts it back for a later heal. */
async function completesAfter(
  request: APIRequestContext,
  missing: string,
  pathOf: (server: Server) => Promise<string>,
) {
  const server = await startServer()
  const context = () => `${missing}\n${server.logs()}`
  try {
    // The warmup runtime loads from the same files, so they stay until it is done.
    await expect.poll(server.logs, { timeout: 60_000 }).toContain('Cache warmup: Completed')
    const before = await getAbout(request, server)
    const file = join(server.app, 'dist', await pathOf(server))
    const source = await readFile(file, 'utf8')
    await rm(file)

    await getOld(request, server.origin, HOLD_MS)
    await getOld(request, server.origin)
    const health = await request.get(`${server.origin}/_rari/health/runtime`)

    expect(health.status(), context()).toBe(503)
    expect(server.logs(), context()).toMatch(new RegExp(`resync: not restored: .*${missing}`))

    await writeFile(file, source)
    // The next heal attempt comes after the quarantine.
    await expect
      .poll(async () => (await request.get(`${server.origin}/_rari/health/runtime`)).status(), {
        message: missing,
        timeout: 60_000,
        intervals: [2000],
      })
      .toBe(200)
    expect(await getAbout(request, server), context()).toEqual(before)
    expect(await runServerAction(request, server), context()).toMatchObject(RESET)
  } finally {
    await server.stop()
  }
}

/** Breaks the proxy bundle, forces a rebuild, then puts the bundle back for a later heal. */
async function recoversFrom(
  request: APIRequestContext,
  name: string,
  breakBundle: (bundle: string) => Promise<unknown>,
  env: Readonly<Record<string, string>> = {},
) {
  const server = await startServer({ env })
  const context = () => `${name}\n${server.logs()}`
  try {
    const manifest = await readFile(join(server.app, 'dist/server/proxy.json'), 'utf8')
    const bundlePath = /"bundlePath":\s*"([^"]+)"/.exec(manifest)?.[1] ?? ''
    expect(bundlePath).not.toBe('')
    const bundle = join(server.app, 'dist', bundlePath)
    const source = await readFile(bundle, 'utf8')
    await breakBundle(bundle)

    await getOld(request, server.origin, HOLD_MS)
    const whileBroken = await getOld(request, server.origin)
    const health = await request.get(`${server.origin}/_rari/health/runtime`)

    expect(whileBroken.status, context()).not.toBe(REDIRECT.status)
    expect(health.status(), context()).toBe(503)
    expect(server.logs(), name).toContain('Post-rebuild resync failed; keeping slot unhealthy')

    await writeFile(bundle, source)
    // The next heal attempt comes after the quarantine.
    await expect
      .poll(async () => getOld(request, server.origin), {
        message: name,
        timeout: 60_000,
        intervals: [2000],
      })
      .toMatchObject(REDIRECT)
    expect(server.logs(), name).not.toContain('Function not found')
  } finally {
    await server.stop()
  }
}

test.describe('Runtime slot rebuild', () => {
  test('runs the proxy again on a rebuilt slot', async ({ request }) => {
    test.setTimeout(90_000)
    const server = await startServer()
    try {
      expect(await getOld(request, server.origin)).toMatchObject(REDIRECT)

      await getOld(request, server.origin, HOLD_MS)
      const afterRebuild = await getOld(request, server.origin)

      expect(server.logs()).toContain('Rebuilt JS runtime pool slot')
      expect(afterRebuild, server.logs()).toMatchObject(REDIRECT)
      expect(server.logs()).not.toContain('Post-rebuild resync failed')
      expect(server.logs()).not.toContain('Function not found')
    } finally {
      await server.stop()
    }
  })

  test('keeps a slot out of service until the proxy registers on it', async ({ request }) => {
    test.setTimeout(150_000)
    // Each on a server of its own, side by side: every one sits out the pool's 30 s quarantine.
    await Promise.all([
      // Found missing before anything runs in the isolate.
      recoversFrom(request, 'missing bundle', async bundle => rm(bundle)),
      // Rejected by the initializer itself.
      recoversFrom(request, 'bundle without a proxy', async bundle =>
        writeFile(bundle, 'export {}'),
      ),
      // Still pending when the script gives up on it, well inside the pool timeout.
      recoversFrom(
        request,
        'bundle that never loads',
        async bundle =>
          writeFile(bundle, 'await new Promise(resolve => setTimeout(resolve, 60_000))'),
        { RARI_PROMISE_RESOLUTION_TIMEOUT_MS: '2000' },
      ),
    ])
  })

  test('renders pages and runs server actions on a rebuilt slot', async ({ request }) => {
    test.setTimeout(90_000)
    const server = await startServer()
    try {
      const before = await getAbout(request, server)
      expect(before.status, server.logs()).toBe(200)
      expect(before.body).toContain('This is the about page')
      expect(await runServerAction(request, server)).toMatchObject(RESET)

      await getOld(request, server.origin, HOLD_MS)
      const after = await getAbout(request, server)

      expect(server.logs()).toContain('Rebuilt JS runtime pool slot')
      expect(after, server.logs()).toEqual(before)
      expect(await runServerAction(request, server), server.logs()).toMatchObject(RESET)
      expect(server.logs()).not.toContain('Page component app/')
      expect(server.logs()).not.toContain('Post-rebuild resync')
    } finally {
      await server.stop()
    }
  })

  test('keeps a slot out of service until it has all of the app back', async ({ request }) => {
    test.setTimeout(150_000)
    // Side by side for the same reason as the proxy cases above.
    await Promise.all([
      completesAfter(request, 'component app/about/page', async server =>
        bundleOf(server, 'app/about/page'),
      ),
      completesAfter(request, 'server action components/todo/actions', async server =>
        bundleOf(server, 'components/todo/actions'),
      ),
      // Gone as a whole, so nothing in it fails to load: only startup knows it was there.
      completesAfter(request, 'client reference manifest', async () =>
        Promise.resolve('server/client-reference-manifest.json'),
      ),
      completesAfter(request, 'SSR module ', async () => Promise.resolve('ssr/manifest.json')),
    ])
  })

  test('refuses to start when the initializer rejects the proxy', async () => {
    const start = async () => {
      const server = await startServer({
        prepare: async dist => {
          const manifest = await readFile(join(dist, 'server/proxy.json'), 'utf8')
          const bundlePath = /"bundlePath":\s*"([^"]+)"/.exec(manifest)?.[1] ?? ''
          await writeFile(join(dist, bundlePath), 'export {}')
        },
      })
      // Only reached if it did start.
      await server.stop()
    }
    await expect(start()).rejects.toThrow('Failed to register proxy function')
  })

  for (const [app, manifest] of [
    ['without a proxy', null],
    ['whose proxy needs no runtime', { enabled: true, requiresRuntime: false, rules: [] }],
  ] as const) {
    test(`rebuilds the slot of an app ${app}`, async ({ request }) => {
      test.setTimeout(90_000)
      const server = await startServer({
        prepare: async dist => {
          const path = join(dist, 'server/proxy.json')
          await (manifest == null ? rm(path) : writeFile(path, JSON.stringify(manifest)))
        },
      })
      try {
        // A held render is given up on twice over: the render, then the request context cleanup.
        const hold = 2 * POOL_TIMEOUT_MS + 3000
        await request.get(`${server.origin}/runtime-health-blocker?block=1&hold=${hold}`)
        // The health check is the next use of the pool, so it heals the slot.
        const health = await request.get(`${server.origin}/_rari/health/runtime?timeout_ms=10000`)
        expect(health.status(), server.logs()).toBe(200)
        expect(server.logs()).toContain('Rebuilt JS runtime pool slot')
        expect(server.logs()).not.toContain('Post-rebuild resync failed')
      } finally {
        await server.stop()
      }
    })
  }
})
