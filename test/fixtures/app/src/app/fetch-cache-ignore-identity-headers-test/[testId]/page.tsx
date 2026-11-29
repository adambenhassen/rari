import type { PageProps } from 'rari'
import process from 'node:process'

const echoPort = process.env.FETCH_CACHE_ECHO_PORT ?? '3100'
const echoUrl = `http://localhost:${echoPort}/fetch-cache-ignore-headers`

interface IdentityPayload {
  count: number
  authorization: string
  cookie: string
}

function isIdentityPayload(value: unknown): value is IdentityPayload {
  return (
    typeof value === 'object' &&
    value !== null &&
    'count' in value &&
    typeof value.count === 'number' &&
    'authorization' in value &&
    typeof value.authorization === 'string' &&
    'cookie' in value &&
    typeof value.cookie === 'string'
  )
}

export default async function FetchCacheIgnoreIdentityHeadersPage({ params }: Readonly<PageProps>) {
  const testId = encodeURIComponent(String(params.testId))
  const cacheKeyIgnoreHeaders = ['X-Timestamp', 'X-Signature', 'Authorization', 'Cookie']
  const fetchAs = async (user: string) => {
    const response = await fetch(`${echoUrl}?test=${testId}`, {
      headers: {
        'X-Timestamp': user,
        'X-Signature': `sig-${user}`,
        'Authorization': `Bearer ${user}`,
        'Cookie': `session=${user}`,
      },
      rari: { revalidate: 60, cacheKeyIgnoreHeaders },
    })
    const value: unknown = await response.json()
    if (!isIdentityPayload(value)) throw new Error('Invalid fetch cache identity payload')
    return value
  }

  const [userA, userB] = await Promise.all([fetchAs('user-a'), fetchAs('user-b')])

  return (
    <p
      data-testid="fetch-cache-ignore-identity-headers"
      data-user-a-count={userA.count}
      data-user-a-authorization={userA.authorization}
      data-user-a-cookie={userA.cookie}
      data-user-b-count={userB.count}
      data-user-b-authorization={userB.authorization}
      data-user-b-cookie={userB.cookie}
    >
      private fetch responses remain partitioned
    </p>
  )
}
