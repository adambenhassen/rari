import type { PageProps } from 'rari'
import process from 'node:process'

const echoPort = process.env.FETCH_CACHE_ECHO_PORT ?? '3100'
const echoUrl = `http://localhost:${echoPort}/fetch-cache-ignore-headers`

interface EchoPayload {
  count: number
}

function isEchoPayload(value: unknown): value is EchoPayload {
  return (
    typeof value === 'object' &&
    value !== null &&
    'count' in value &&
    typeof value.count === 'number'
  )
}

export default async function FetchCacheIgnorePolicyPage({ params }: Readonly<PageProps>) {
  const url = `${echoUrl}?test=${encodeURIComponent(String(params.testId))}`
  const [optedInResponse, unoptedResponse] = await Promise.all([
    fetch(url, {
      rari: { revalidate: 60, cacheKeyIgnoreHeaders: ['X-Signature'] },
    }),
    fetch(url, { rari: { revalidate: 60 } }),
  ])
  const optedIn: unknown = await optedInResponse.json()
  const unopted: unknown = await unoptedResponse.json()
  if (!isEchoPayload(optedIn) || !isEchoPayload(unopted)) {
    throw new Error('Invalid fetch cache policy payload')
  }

  return (
    <p
      data-testid="fetch-cache-ignore-policy"
      data-opted-in-count={optedIn.count}
      data-unopted-count={unopted.count}
    >
      cache key policies remain isolated
    </p>
  )
}
