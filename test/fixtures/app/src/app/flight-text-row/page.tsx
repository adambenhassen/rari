import { Suspense } from 'react'
import { ARTICLE_BODY } from '../../lib/flight-article-body'
import { ArticleBody } from './article-body'

async function DelayedArticle() {
  await new Promise<void>(resolve => {
    setTimeout(resolve, 200)
  })
  return <ArticleBody body={ARTICLE_BODY} />
}

export default function FlightTextRowPage() {
  return (
    <main>
      <h1>Flight text row</h1>
      <Suspense fallback={<p>Loading article</p>}>
        <DelayedArticle />
      </Suspense>
    </main>
  )
}
