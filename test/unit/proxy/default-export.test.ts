import type { SimpleProxyResult, SimpleRequest } from '@rari/proxy/runtime/shared/types'
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import { initializeProxyExecutor } from '@rari/proxy/runtime/executor'
import { afterEach, describe, expect, it } from 'vite-plus/test'

const here = path.dirname(fileURLToPath(import.meta.url))

describe('initializeProxyExecutor', () => {
  afterEach(() => {
    Reflect.deleteProperty(globalThis, '~rariExecuteProxy')
  })

  it('runs a proxy that is the default export', async () => {
    const initialized = await initializeProxyExecutor(
      path.join(here, 'fixtures/default-export-proxy.ts'),
      path.resolve(here, '../../../packages/rari/src/proxy/http/request.ts'),
    )
    expect(initialized).toBe(true)

    // oxlint-disable-next-line typescript/no-unsafe-type-assertion registered by the initializer
    const execute = Reflect.get(globalThis, '~rariExecuteProxy') as (
      request: SimpleRequest,
    ) => Promise<SimpleProxyResult>
    const result = await execute({ url: 'http://localhost/a', method: 'GET', headers: {} })

    expect(result.response?.status).toBe(403)
  })
})
