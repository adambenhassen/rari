import type { PageProps } from 'rari'

function renderMarker() {
  return `proxy-render-${crypto.randomUUID()}`
}

export default function ProxyPage({ searchParams }: PageProps) {
  return (
    <>
      <p>{renderMarker()}</p>
      <p>{`proxy-user-${String(searchParams.u)}`}</p>
    </>
  )
}
