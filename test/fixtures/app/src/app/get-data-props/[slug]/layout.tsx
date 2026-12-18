import type { ReactNode } from 'react'

export function generateMetadata({
  renderFailure,
  renderNotFound,
  pageRequestDataFailure,
}: Readonly<{
  renderFailure?: boolean
  renderNotFound?: boolean
  pageRequestDataFailure?: boolean
}>) {
  if (renderFailure || renderNotFound || pageRequestDataFailure) {
    return { title: 7 }
  }
  return {}
}

export default async function GetDataPropsLayout({ children }: Readonly<{ children: ReactNode }>) {
  return children
}
