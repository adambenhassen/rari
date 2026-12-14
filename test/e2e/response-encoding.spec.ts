import { randomUUID } from 'node:crypto'
import { request as httpRequest } from 'node:http'
import { brotliDecompressSync, gunzipSync, zstdDecompressSync } from 'node:zlib'
import { expect, test } from '@playwright/test'

interface RawResponse {
  status: number | undefined
  contentEncoding: string | undefined
  cacheStatus: string | undefined
  body: Buffer
}

function headerValue(value: string | readonly string[] | undefined): string | undefined {
  if (typeof value === 'string' || value === undefined) return value

  return value.join(', ')
}

// Reads the bytes as sent: Playwright's request API decodes bodies, which would hide a wrong
// Content-Encoding header.
async function getRaw(url: URL, acceptEncoding: string): Promise<RawResponse> {
  return new Promise((resolve, reject) => {
    const req = httpRequest(url, { headers: { 'accept-encoding': acceptEncoding } }, res => {
      const chunks: Buffer[] = []
      res.on('data', (chunk: Buffer) => {
        chunks.push(chunk)
      })
      res.on('end', () => {
        resolve({
          status: res.statusCode,
          contentEncoding: headerValue(res.headers['content-encoding']),
          cacheStatus: headerValue(res.headers['x-cache']),
          body: Buffer.concat(chunks),
        })
      })
    })
    req.on('error', reject)
    req.end()
  })
}

function decode(contentEncoding: string | undefined, body: Buffer): Buffer {
  switch (contentEncoding) {
    case undefined:
      return body
    case 'gzip':
      return gunzipSync(body)
    case 'br':
      return brotliDecompressSync(body)
    case 'zstd':
      return zstdDecompressSync(body)
    default:
      throw new Error(`unexpected content-encoding: ${contentEncoding}`)
  }
}

test('a cache miss and the hit after it serve each Accept-Encoding with a matching header and the same body', async ({
  baseURL,
}) => {
  const pageUrl = (caseId: string) =>
    new URL(`/server-response-metadata?mode=healthy&case=${caseId}`, baseURL)

  const identityUrl = pageUrl(`identity-${randomUUID()}`)
  const identity = await getRaw(identityUrl, 'identity')
  expect(identity.status).toBe(200)
  expect(identity.cacheStatus).toBe('MISS')
  expect(identity.contentEncoding).toBeUndefined()
  expect(identity.body.toString('utf8')).toContain('<p data-testid="response-mode">healthy</p>')

  const identityHit = await getRaw(identityUrl, 'identity')
  expect(identityHit.status).toBe(200)
  expect(identityHit.cacheStatus).toBe('HIT')
  expect(identityHit.contentEncoding).toBeUndefined()
  expect(identityHit.body.equals(identity.body)).toBe(true)

  for (const encoding of ['gzip', 'br', 'zstd'] as const) {
    const url = pageUrl(`${encoding}-${randomUUID()}`)
    const miss = await getRaw(url, encoding)

    expect(miss.status).toBe(200)
    expect(miss.cacheStatus).toBe('MISS')
    expect(miss.contentEncoding).toBe(encoding)
    expect(decode(miss.contentEncoding, miss.body).equals(identity.body)).toBe(true)

    // The second request is answered from the cache, which must hold the same variant.
    const hit = await getRaw(url, encoding)

    expect(hit.status).toBe(200)
    expect(hit.cacheStatus).toBe('HIT')
    expect(hit.contentEncoding).toBe(encoding)
    expect(decode(hit.contentEncoding, hit.body).equals(identity.body)).toBe(true)
  }
})
