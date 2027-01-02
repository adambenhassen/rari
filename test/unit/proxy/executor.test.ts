import path from 'node:path'
import { afterEach, describe, expect, it, vi } from 'vite-plus/test'
import { initializeProxyExecutor } from '../../../packages/rari/src/proxy/runtime/executor'
import { processProxyResult } from '../../../packages/rari/src/proxy/runtime/shared/process-result'
import { isFunction } from '../../../packages/rari/src/shared/utils/type-guards'

const REQUEST_MODULE = path.resolve(
  import.meta.dirname,
  '../../../packages/rari/src/proxy/http/request.ts',
)

const REQUEST = { url: 'http://localhost/proxy-p', method: 'GET', headers: {} }

async function execute(source: string): Promise<unknown> {
  const module = `data:text/javascript,${encodeURIComponent(source)}`
  expect(await initializeProxyExecutor(module, REQUEST_MODULE)).toBe(true)
  const run: unknown = Reflect.get(globalThis, '~rariExecuteProxy')
  if (!isFunction(run)) throw new Error('the executor is not registered')
  return run(REQUEST)
}

// The proxy is the app's code, so nothing holds what it returns to the declared type.
async function processValue(value: unknown): Promise<unknown> {
  return await Reflect.apply(processProxyResult, undefined, [value])
}

describe('a failed proxy run', () => {
  afterEach(() => {
    Reflect.deleteProperty(globalThis, '~rariExecuteProxy')
    vi.restoreAllMocks()
  })

  it.each([
    ['the proxy throws', "export function proxy() { throw new Error('boom') }"],
    ['the proxy rejects', "export async function proxy() { throw new Error('boom') }"],
    [
      'the matcher check throws',
      "export const config = { get matcher() { throw new Error('boom') } }\nexport function proxy() {}",
    ],
  ])('rejects when %s', async (_case, source) => {
    const log = vi.spyOn(console, 'error').mockImplementation(() => {})

    await expect(execute(source)).rejects.toThrow('boom')
    expect(log).toHaveBeenCalled()
  })

  it.each([false, 0, '', 'ok', {}, { headers: new Headers() }])(
    'rejects a result that is not a response: %j',
    async value => {
      await expect(processValue(value)).rejects.toThrow('not a response')
    },
  )

  it.each([
    ['ok', 'string'],
    [{}, 'object with keys []'],
    [{ allow: true, user: 'a' }, 'object with keys [allow, user]'],
  ])('says what was returned for %j', async (value, returned) => {
    await expect(processValue(value)).rejects.toThrow(`not a response: ${returned}`)
  })

  it.each([null, undefined])('continues on %s', async value => {
    expect(await processValue(value)).toEqual({ continue: true })
  })
})

describe('a proxy response whose body cannot be read', () => {
  afterEach(() => {
    vi.restoreAllMocks()
  })

  const failingStream = new ReadableStream({
    start(controller) {
      controller.error(new Error('stream failed'))
    },
  })

  // Rendering the page instead would undo a block.
  it.each([
    ['already consumed', 'Forbidden', true],
    ['a failing stream', failingStream, false],
  ])('keeps its status and may not be stored: %s', async (_case, body, consume) => {
    const log = vi.spyOn(console, 'error').mockImplementation(() => {})
    const response = new Response(body, {
      status: 403,
      headers: { 'cache-control': 'public, max-age=60' },
    })
    if (consume) await response.text()

    expect(await processValue(response)).toMatchObject({
      continue: false,
      response: { status: 403, headers: { 'cache-control': 'no-store' }, body: undefined },
    })
    expect(log).toHaveBeenCalled()
  })

  it('keeps its status and may not be stored: a body that is not text', async () => {
    const log = vi.spyOn(console, 'warn').mockImplementation(() => {})
    const response = {
      status: 403,
      headers: new Headers({ 'cache-control': 'public, max-age=60' }),
      body: { reason: 'Forbidden' },
    }

    expect(await processValue(response)).toMatchObject({
      continue: false,
      response: { status: 403, headers: { 'cache-control': 'no-store' }, body: undefined },
    })
    expect(log).toHaveBeenCalled()
  })
})
