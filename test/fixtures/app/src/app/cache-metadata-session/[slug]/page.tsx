import type { Metadata, PageProps } from 'rari'
import { headers } from 'rari/headers'

const pageCallsBySlug = new Map<string, number>()
const metadataCallsBySlug = new Map<string, number>()

export async function generateMetadata({ params }: Readonly<PageProps>): Promise<Metadata> {
  const slug = String(params.slug)
  if (slug.startsWith('fallback-')) {
    const metadataCallCount = metadataCallsBySlug.get(slug) ?? 0
    metadataCallsBySlug.set(slug, metadataCallCount + 1)
    if (metadataCallCount === 0) return { title: 'Cached metadata before failure' }

    const requestHeaders = await headers()
    if (requestHeaders.get('x-read-metadata') === 'true') {
      const session = requestHeaders.get('x-session') ?? 'anonymous'
      return { title: `Session ${session}` }
    }
    return { title: 'Metadata without request-data flag' }
  }

  const session = (await headers()).get('x-session') ?? 'anonymous'
  return { title: `Session ${session}` }
}

export default function CacheMetadataSessionPage({ params }: Readonly<PageProps>) {
  const slug = String(params.slug)
  const pageCallCount = pageCallsBySlug.get(slug) ?? 0
  pageCallsBySlug.set(slug, pageCallCount + 1)
  if (slug.startsWith('fallback-') && pageCallCount > 0) {
    throw new Error('page render failed after metadata read request data')
  }

  return <p>Session metadata page</p>
}
