import type { Metadata, PageProps } from 'rari'
import RefreshGetDataButton from './RefreshGetDataButton'

const responseAvailability = globalThis as typeof globalThis & {
  markResponseUnavailable: (retryAfterSeconds?: number) => void
}

export function generateStaticParams() {
  return [
    { slug: 'warmup' },
    { slug: 'unavailable' },
    { slug: 'fast-cache' },
    { slug: 'warmup-failure' },
  ]
}

const callsByCase = new Map<string, number>()
const callsBySlug = new Map<string, number>()

function recordFailureCaseCall(failure: string, caseKey: string): number | undefined {
  if (
    failure !== 'second-call' &&
    failure !== 'second-notfound' &&
    failure !== 'render-second-call'
  ) {
    return undefined
  }

  const callCount = callsByCase.get(caseKey) ?? 0
  callsByCase.set(caseKey, callCount + 1)
  return callCount
}

export function getData({ params, searchParams }: Readonly<PageProps>) {
  const slug = String(params.slug)
  if (slug === 'warmup-failure') throw new Error('getData failed during warmup')

  let getDataCallCount: number | undefined
  if (slug === 'fast-cache') {
    getDataCallCount = (callsBySlug.get(slug) ?? 0) + 1
    callsBySlug.set(slug, getDataCallCount)
  }

  const failure = String(searchParams.getDataFailure)
  if (failure === 'throw') throw new Error('getData failed')
  if (failure === 'array') return { props: ['invalid'] }
  if (failure === 'notfound-array') return { notFound: true, props: ['invalid'] }
  const callCount = recordFailureCaseCall(failure, String(searchParams.case))
  if (failure === 'second-call' && callCount === 1) throw new Error('getData failed on second call')
  if (failure === 'second-notfound' && callCount != null && callCount >= 1) {
    return { notFound: true }
  }
  const renderFailure = failure === 'render-second-call' && callCount != null && callCount >= 1

  const props: { n: number; getDataCallCount?: number; renderFailure?: boolean } = {
    n: slug === 'metadata-cache' ? 42 : Math.floor(Math.random() * Number.MAX_SAFE_INTEGER),
  }
  if (getDataCallCount != null) props.getDataCallCount = getDataCallCount
  if (renderFailure) props.renderFailure = true

  return { props }
}

export async function generateMetadata({
  n,
  params,
  renderFailure,
}: Readonly<{
  n: number
  params: Readonly<{ slug: string }>
  renderFailure?: boolean
}>): Promise<Metadata> {
  await new Promise<void>(resolve => {
    setTimeout(resolve, 25)
  })
  if (params.slug === 'unavailable') responseAvailability.markResponseUnavailable()
  if (renderFailure) throw new Error('metadata render failed')
  if (params.slug === 'metadata-cache') {
    const version = Math.floor(Math.random() * Number.MAX_SAFE_INTEGER)
    return { title: `Request data ${n} version ${version}` }
  }
  return { title: `Request data ${n}` }
}

export default function GetDataPropsPage({
  n,
  getDataCallCount,
  renderFailure,
}: Readonly<{ n: number; getDataCallCount?: number; renderFailure?: boolean }>) {
  if (renderFailure) throw new Error('page render failed')

  return (
    <>
      <p data-testid="request-data-id">{n}</p>
      {getDataCallCount != null && <p data-testid="get-data-call-count">{getDataCallCount}</p>}
      <RefreshGetDataButton />
    </>
  )
}
