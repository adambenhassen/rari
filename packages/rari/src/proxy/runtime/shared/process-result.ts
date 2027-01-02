import type { ResponseLike, SimpleProxyResult } from './types'
import { isFunction } from '@/shared/utils/type-guards'
import { applyResponseCookies, collectAllHeaders, extractProxyHeaders } from './headers'

// The server reads each Cache-Control field on its own, and `Headers` only hands them back
// joined. rari's runtime provides the lookup that keeps them apart.
function cacheControlFields(headers: ResponseLike['headers']): string[] | undefined {
  const headerValues: unknown = Reflect.get(globalThis, '~rariHeaderValues')
  if (!isFunction(headerValues) || !(headers instanceof Headers)) return undefined

  // oxlint-disable-next-line typescript/no-unsafe-type-assertion rari runtime lookup
  return headerValues(headers, 'cache-control') as string[]
}

export function checkForRewrite(result: ResponseLike | null): SimpleProxyResult | null {
  if (!result) return null

  const rewriteHeader = result.headers?.get?.('x-rari-proxy-rewrite')

  if (rewriteHeader != null) {
    // The server needs this to decide whether the rewritten request may use its caches.
    const cacheControl = result.headers?.get?.('cache-control')
    return {
      continue: false,
      rewrite: rewriteHeader,
      responseHeaders: cacheControl != null ? { 'cache-control': cacheControl } : undefined,
      cacheControlFields: cacheControlFields(result.headers),
    }
  }

  return null
}

export function checkForRedirect(result: ResponseLike | null): SimpleProxyResult | null {
  if (result?.status == null) return null

  const location = result.headers?.get?.('location')

  if (location != null && location !== '' && result.status >= 300 && result.status < 400) {
    return {
      continue: false,
      redirect: {
        destination: location,
        permanent: result.status === 301 || result.status === 308,
      },
    }
  }

  return null
}

export function handleContinueWithHeaders(result: ResponseLike): SimpleProxyResult {
  const { requestHeaders, responseHeaders = {} } = extractProxyHeaders(result.headers)
  applyResponseCookies(result, responseHeaders)
  return {
    continue: true,
    requestHeaders,
    responseHeaders: Object.keys(responseHeaders).length > 0 ? responseHeaders : undefined,
    cacheControlFields: cacheControlFields(result.headers),
  }
}

export async function handleDirectResponse(result: ResponseLike): Promise<SimpleProxyResult> {
  const headers = collectAllHeaders(result.headers)
  applyResponseCookies(result, headers)

  // The proxy's status stands when its body is lost, so a block stays a block, but nothing may
  // keep that response.
  let body: string | undefined
  try {
    if (result.text && typeof result.text === 'function') {
      body = await result.text()
    } else if (result.body != null && typeof result.body === 'string') {
      body = result.body
    } else if (result.body != null) {
      console.warn('[rari] Proxy: Response body is not extractable as text')
      headers['cache-control'] = 'no-store'
    }
  } catch (error) {
    console.error('[rari] Proxy: Failed to extract response body:', error)
    headers['cache-control'] = 'no-store'
  }

  return {
    continue: false,
    response: {
      status: result.status ?? 200,
      headers,
      body,
    },
  }
}

export async function processProxyResult(
  result: ResponseLike | null | undefined,
): Promise<SimpleProxyResult> {
  if (result === null || result === undefined) return { continue: true }

  const rewriteResult = checkForRewrite(result)

  if (rewriteResult) return rewriteResult

  const redirectResult = checkForRedirect(result)

  if (redirectResult) return redirectResult

  const continueHeader = result.headers?.get?.('x-rari-proxy-continue')

  if (continueHeader === 'true') return handleContinueWithHeaders(result)

  if (result.status != null) return handleDirectResponse(result)

  // The keys alone: the values may hold what must not be logged.
  const returned =
    typeof result === 'object'
      ? `object with keys [${Object.keys(result).join(', ')}]`
      : typeof result
  throw new Error(`proxy returned a value that is not a response: ${returned}`)
}
