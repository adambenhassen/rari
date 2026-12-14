import { expect, test } from '@playwright/test'
import { ARTICLE_BODY } from '../fixtures/app/src/lib/flight-article-body'
import { waitForRariRuntime } from './shared/helpers'

const PAGE_PATH = '/flight-text-row'

// React Flight sends a string of 1024 characters or more as a text row, `<id>:T<hex byte length>,<text>`.
const EXPECTED_TEXT_ROW = `:T${Buffer.byteLength(ARTICLE_BODY, 'utf8').toString(16)},${ARTICLE_BODY}`

// Each embedded push is `(self.__rari_f=self.__rari_f||[]).push(<json>)</script>`. A `<` inside the
// JSON is written as the escape backslash-u-0-0-3-c, so the first `)</script>` after a push is the end of its argument.
function embeddedPushes(html: string): unknown[] {
  const pushes: unknown[] = []
  for (const match of html.matchAll(/__rari_f[^<]*?\.push\((.*?)\)<\/script>/g)) {
    const item: unknown = JSON.parse(match[1])
    pushes.push(item)
  }
  return pushes
}

test.describe('Flight text row', () => {
  test('SSR HTML carries the article text row once and no base64 copy', async ({ request }) => {
    const response = await request.get(PAGE_PATH)
    expect(response.status()).toBe(200)
    const html = await response.text()

    expect(html).not.toMatch(/\.push\(\[2,/)

    const pushes = embeddedPushes(html)
    expect(pushes.some(item => Array.isArray(item))).toBe(false)

    const text = pushes.filter((item): item is string => typeof item === 'string').join('')
    expect(text.split(EXPECTED_TEXT_ROW)).toHaveLength(2)
  })

  test('hydrates the article body from the embedded payload, byte for byte', async ({ page }) => {
    const hydrationErrors: string[] = []
    page.on('console', message => {
      if (message.type() === 'error' && /hydrat/i.test(message.text())) {
        hydrationErrors.push(message.text())
      }
    })

    // A failed embedded parse falls back to refetching the RSC payload with this Accept header.
    const rscRequests: string[] = []
    page.on('request', request => {
      const headers: Partial<Record<string, string>> = request.headers()
      if (headers.accept?.includes('text/x-component')) rscRequests.push(request.url())
    })

    await page.goto(PAGE_PATH)
    await waitForRariRuntime(page)

    const article = page.getByTestId('article-body')
    await expect(article).toHaveAttribute('data-hydrated', 'true')
    expect(await article.textContent()).toBe(ARTICLE_BODY)

    const queueJson = await page.evaluate(() => {
      const flight: unknown = Reflect.get(window, '__rari_f')
      return JSON.stringify(flight ?? null)
    })
    const queue: unknown = JSON.parse(queueJson)
    const items: unknown[] = Array.isArray(queue) ? queue : []
    expect(items.some(item => Array.isArray(item))).toBe(false)

    const text = items.filter((item): item is string => typeof item === 'string').join('')
    expect(text).toContain(EXPECTED_TEXT_ROW)
    expect(hydrationErrors).toEqual([])
    expect(rscRequests).toEqual([])
  })
})
