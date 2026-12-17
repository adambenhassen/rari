import type { Metadata, PageProps } from 'rari'

const callsByCase = new Map<string, number>()

export function getData({ searchParams }: Readonly<PageProps>) {
  const cacheCase = String(searchParams.case)
  const callCount = callsByCase.get(cacheCase) ?? 0
  callsByCase.set(cacheCase, callCount + 1)

  return { props: { callCount, renderFailure: callCount >= 1 } }
}

export function generateMetadata({
  renderFailure,
}: Readonly<{ renderFailure: boolean }>): Metadata {
  if (renderFailure) throw new Error('loading route metadata render failed')
  return { title: 'Loading route render fallback' }
}

export default function GetDataRenderLoadingPage({
  callCount,
  renderFailure,
}: Readonly<{ callCount: number; renderFailure: boolean }>) {
  if (renderFailure) throw new Error('loading route page render failed')

  return <p data-testid="loading-route-call-count">{callCount}</p>
}
