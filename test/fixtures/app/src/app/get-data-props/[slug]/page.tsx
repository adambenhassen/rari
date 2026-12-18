import type { Metadata, PageProps } from 'rari'
import { notFound } from 'rari'
import { headers } from 'rari/headers'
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
    failure !== 'render-second-call' &&
    failure !== 'render-notfound-second-call' &&
    failure !== 'request-metadata-render-second-call' &&
    failure !== 'request-render-second-call' &&
    failure !== 'unavailable-render-second-call'
  ) {
    return undefined
  }

  const callCount = callsByCase.get(caseKey) ?? 0
  callsByCase.set(caseKey, callCount + 1)
  return callCount
}

function renderFailureProps(failure: string, callCount: number | undefined) {
  if (failure === 'render-second-call') {
    return { renderFailure: callCount != null && callCount >= 1 }
  }
  if (failure === 'render-notfound-second-call') {
    return { renderNotFound: callCount != null && callCount >= 1 }
  }
  if (failure === 'request-metadata-render-second-call') {
    const renderFailure = callCount != null && callCount >= 1
    return { renderFailure, requestMetadataFailure: renderFailure }
  }
  if (failure === 'request-render-second-call') {
    return { requestRenderFailure: callCount != null && callCount >= 1 }
  }
  if (failure === 'unavailable-render-second-call' && callCount != null && callCount >= 1) {
    responseAvailability.markResponseUnavailable(17)
    return { unavailableRenderFailure: true }
  }
  return {}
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
  if (failure === 'read-render-call-count') {
    return { props: { n: callsByCase.get(String(searchParams.case)) ?? 0 } }
  }
  const callCount = recordFailureCaseCall(failure, String(searchParams.case))
  if (failure === 'second-call' && callCount === 1) throw new Error('getData failed on second call')
  if (failure === 'second-notfound' && callCount != null && callCount >= 1) {
    return { notFound: true }
  }
  const props = {
    n: slug === 'metadata-cache' ? 42 : Math.floor(Math.random() * Number.MAX_SAFE_INTEGER),
    ...(getDataCallCount != null ? { getDataCallCount } : {}),
    ...renderFailureProps(failure, callCount),
  }

  return { props }
}

export async function generateMetadata({
  n,
  params,
  renderFailure,
  requestMetadataFailure,
  requestRenderFailure,
}: Readonly<{
  n: number
  params: Readonly<{ slug: string }>
  renderFailure?: boolean
  requestMetadataFailure?: boolean
  requestRenderFailure?: boolean
}>): Promise<Metadata> {
  await new Promise<void>(resolve => {
    setTimeout(resolve, 25)
  })
  if (params.slug === 'unavailable') responseAvailability.markResponseUnavailable()
  if (requestMetadataFailure) await headers()
  if (renderFailure || requestRenderFailure) throw new Error('metadata render failed')
  if (params.slug === 'metadata-cache') {
    const version = Math.floor(Math.random() * Number.MAX_SAFE_INTEGER)
    return { title: `Request data ${n} version ${version}` }
  }
  return { title: `Request data ${n}` }
}

export default async function GetDataPropsPage({
  n,
  getDataCallCount,
  renderFailure,
  renderNotFound: renderNotFoundOnPage,
  unavailableRenderFailure,
  requestRenderFailure,
}: Readonly<{
  n: number
  getDataCallCount?: number
  renderFailure?: boolean
  renderNotFound?: boolean
  unavailableRenderFailure?: boolean
  requestRenderFailure?: boolean
}>) {
  if (renderFailure) throw new Error('page render failed')
  if (renderNotFoundOnPage) notFound()
  if (unavailableRenderFailure) {
    throw new Error('page render failed while response unavailable')
  }
  if (requestRenderFailure) {
    await headers()
    throw new Error('page render failed after reading request data')
  }

  return (
    <>
      <p data-testid="request-data-id">{n}</p>
      {getDataCallCount != null && <p data-testid="get-data-call-count">{getDataCallCount}</p>}
      <RefreshGetDataButton />
    </>
  )
}
