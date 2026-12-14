'use client'

import { useSyncExternalStore } from 'react'

function subscribe(): () => void {
  return () => {}
}

export function ArticleBody({ body }: Readonly<{ body: string }>) {
  const hydrated = useSyncExternalStore(
    subscribe,
    () => true,
    () => false,
  )

  return (
    <article data-testid="article-body" data-hydrated={hydrated ? 'true' : 'false'}>
      {body}
    </article>
  )
}
