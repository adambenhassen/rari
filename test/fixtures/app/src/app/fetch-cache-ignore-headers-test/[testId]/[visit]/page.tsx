import type { PageProps } from 'rari'
import process from 'node:process'

const echoPort = process.env.FETCH_CACHE_ECHO_PORT ?? '3100'
const echoUrl = `http://localhost:${echoPort}/fetch-cache-ignore-headers`

interface EchoPayload {
  count: number
  timestamp: string
  signature: string
}

function isEchoPayload(value: unknown): value is EchoPayload {
  return (
    typeof value === 'object' &&
    value !== null &&
    'count' in value &&
    typeof value.count === 'number' &&
    'timestamp' in value &&
    typeof value.timestamp === 'string' &&
    'signature' in value &&
    typeof value.signature === 'string'
  )
}

export default async function FetchCacheIgnoreHeadersPage({ params }: Readonly<PageProps>) {
  const timestamp = String(params.visit)
  const signature = `sig-${String(params.visit)}`
  const url = `${echoUrl}?test=${encodeURIComponent(String(params.testId))}`
  const fetchEcho = async (
    requestTimestamp: string,
    requestSignature: string,
    ignoredHeaders: readonly string[],
  ) => {
    const response = await fetch(url, {
      headers: {
        'X-Timestamp': requestTimestamp,
        'X-Signature': requestSignature,
      },
      rari: {
        revalidate: 60,
        cacheKeyIgnoreHeaders: [...ignoredHeaders],
      },
    })
    const result: unknown = await response.json()
    if (!isEchoPayload(result)) throw new Error('Invalid fetch cache header payload')
    return result
  }
  const [result, concurrentResult] = await Promise.all([
    fetchEcho(timestamp, signature, ['X-Timestamp', 'X-Signature']),
    fetchEcho(`${timestamp}-parallel`, `${signature}-parallel`, ['x-timestamp', 'x-signature']),
  ])

  return (
    <p
      data-testid="fetch-cache-ignore-headers"
      data-count={result.count}
      data-timestamp={result.timestamp}
      data-signature={result.signature}
      data-concurrent-count={concurrentResult.count}
      data-concurrent-timestamp={concurrentResult.timestamp}
      data-concurrent-signature={concurrentResult.signature}
    >
      {`count=${result.count}`}
    </p>
  )
}
