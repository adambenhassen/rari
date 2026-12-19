import type { Metadata, PageProps } from 'rari'
import { headers } from 'rari/headers'

const pageCallsBySlug = new Map<string, number>()
const metadataCallsBySlug = new Map<string, number>()

export function getData() {
  return { props: { loaded: true } }
}

export async function generateMetadata({ params }: Readonly<PageProps>): Promise<Metadata> {
  const slug = String(params.slug)
  const metadataCallCount = metadataCallsBySlug.get(slug) ?? 0
  metadataCallsBySlug.set(slug, metadataCallCount + 1)
  if (metadataCallCount === 0) return { title: 'Cached metadata before failure' }

  const session = (await headers()).get('x-session') ?? 'anonymous'
  return { title: `Session ${session}` }
}

export default function CacheMetadataFallbackPage({ params }: Readonly<PageProps>) {
  const slug = String(params.slug)
  const pageCallCount = pageCallsBySlug.get(slug) ?? 0
  pageCallsBySlug.set(slug, pageCallCount + 1)
  if (pageCallCount > 0) throw new Error('page render failed after metadata read request data')

  return <p>Metadata fallback page</p>
}
