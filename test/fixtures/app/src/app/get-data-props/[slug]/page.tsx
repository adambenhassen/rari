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
    { slug: 'public-warmup-fallback' },
    { slug: 'private-warmup-fallback' },
  ]
}

const callsByCase = new Map<string, number>()
const callsBySlug = new Map<string, number>()
const callsByWarmupFallbackSlug = new Map<string, number>()
const pageCallsByCase = new Map<string, number>()
const pageCallsBySlug = new Map<string, number>()

function recordFailureCaseCall(failure: string, caseKey: string): number | undefined {
  if (
    failure !== 'second-call' &&
    failure !== 'second-notfound' &&
    failure !== 'render-second-call' &&
    failure !== 'render-notfound-second-call' &&
    failure !== 'page-request-data-render-second-call' &&
    failure !== 'unavailable-render-second-call'
  ) {
    return undefined
  }

  const callCount = callsByCase.get(caseKey) ?? 0
  callsByCase.set(caseKey, callCount + 1)
  return callCount
}

function renderFailureProps(failure: string, callCount: number | undefined) {
  if (failure === 'render-first-call') {
    return { renderFailure: true }
  }
  if (failure === 'render-second-call') {
    return { renderFailure: callCount != null && callCount >= 1 }
  }
  if (failure === 'render-notfound-second-call') {
    return { renderNotFound: callCount != null && callCount >= 1 }
  }
  if (failure === 'page-request-data-render-second-call') {
    const renderFailure = callCount != null && callCount >= 1
    return { renderFailure, pageRequestDataFailure: renderFailure }
  }
  if (failure === 'unavailable-render-second-call' && callCount != null && callCount >= 1) {
    responseAvailability.markResponseUnavailable(17)
    return { unavailableRenderFailure: true }
  }
  return {}
}

function pageCallCountProps(failure: string, slug: string, caseKey: string) {
  if (failure === 'read-page-call-count') {
    const pageCallCount = pageCallsByCase.get(caseKey) ?? 0
    return { props: { n: pageCallCount, pageCallCount } }
  }
  if (failure === 'read-warmup-page-call-count') {
    const pageCallCount = pageCallsBySlug.get(slug) ?? 0
    return { props: { n: pageCallCount, pageCallCount } }
  }
  return undefined
}

function shouldFailWarmupFallback(slug: string): boolean {
  if (slug !== 'public-warmup-fallback' && slug !== 'private-warmup-fallback') return false

  const warmupCallCount = callsByWarmupFallbackSlug.get(slug) ?? 0
  callsByWarmupFallbackSlug.set(slug, warmupCallCount + 1)
  return warmupCallCount >= 1
}

function resetWarmupFallbackCounter(slug: string): void {
  if (slug !== 'public-warmup-fallback' && slug !== 'private-warmup-fallback') return

  callsByWarmupFallbackSlug.set(slug, 0)
}

function warmupFallbackRenderFailure(slug: string, failure: string): boolean {
  if (failure === 'reset-warmup-fallback-count') {
    resetWarmupFallbackCounter(slug)
    return false
  }

  return shouldFailWarmupFallback(slug)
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
  const caseKey = String(searchParams.case)
  const pageCallCount = pageCallCountProps(failure, slug, caseKey)
  if (pageCallCount != null) return pageCallCount
  const callCount = recordFailureCaseCall(failure, caseKey)
  if (failure === 'second-call' && callCount === 1) throw new Error('getData failed on second call')
  if (failure === 'second-notfound' && callCount != null && callCount >= 1) {
    return { notFound: true }
  }
  const props = {
    n: slug === 'metadata-cache' ? 42 : Math.floor(Math.random() * Number.MAX_SAFE_INTEGER),
    slug,
    caseKey: String(searchParams.case),
    ...(getDataCallCount != null ? { getDataCallCount } : {}),
    ...renderFailureProps(failure, callCount),
    ...(warmupFallbackRenderFailure(slug, failure) ? { renderFailure: true } : {}),
  }

  return { props }
}

export async function generateMetadata({
  n,
  params,
  renderFailure,
  renderNotFound,
}: Readonly<{
  n: number
  params: Readonly<{ slug: string }>
  renderFailure?: boolean
  renderNotFound?: boolean
}>): Promise<Metadata> {
  await new Promise<void>(resolve => {
    setTimeout(resolve, 25)
  })
  if (params.slug === 'unavailable') responseAvailability.markResponseUnavailable()
  if (renderFailure || renderNotFound) throw new Error('metadata render failed')
  if (params.slug === 'metadata-cache') {
    const version = Math.floor(Math.random() * Number.MAX_SAFE_INTEGER)
    return { title: `Request data ${n} version ${version}` }
  }
  return { title: `Request data ${n}` }
}

export default async function GetDataPropsPage({
  n,
  slug,
  caseKey,
  pageCallCount,
  getDataCallCount,
  renderFailure,
  renderNotFound: renderNotFoundOnPage,
  pageRequestDataFailure,
  unavailableRenderFailure,
}: Readonly<{
  n: number
  slug?: string
  caseKey?: string
  pageCallCount?: number
  getDataCallCount?: number
  renderFailure?: boolean
  renderNotFound?: boolean
  pageRequestDataFailure?: boolean
  unavailableRenderFailure?: boolean
}>) {
  if (caseKey != null) {
    pageCallsByCase.set(caseKey, (pageCallsByCase.get(caseKey) ?? 0) + 1)
  }
  if (slug != null) {
    pageCallsBySlug.set(slug, (pageCallsBySlug.get(slug) ?? 0) + 1)
  }
  if (pageRequestDataFailure) {
    await headers()
    throw new Error('page render failed after reading request data')
  }
  if (renderFailure) throw new Error('page render failed')
  if (renderNotFoundOnPage) notFound()
  if (unavailableRenderFailure) {
    throw new Error('page render failed while response unavailable')
  }
  return (
    <>
      <p data-testid="request-data-id">{n}</p>
      {pageCallCount != null && <p data-testid="page-call-count">{pageCallCount}</p>}
      {getDataCallCount != null && <p data-testid="get-data-call-count">{getDataCallCount}</p>}
      <RefreshGetDataButton />
    </>
  )
}
