import { expect, test } from '@playwright/test'
import { waitForCacheWarmup } from './shared/cache-warmup-helpers'
import { submitAndWaitForAction } from './shared/server-action-helpers'

const BLOG_HELLO_WORLD_URL = /\/blog\/hello-world$/
const BLOG_TYPESCRIPT_TIPS_URL = /\/blog\/typescript-tips$/
const PRODUCTS_ELECTRONICS_LAPTOP_URL = /\/products\/electronics\/laptop-123$/
const PRODUCTS_BOOKS_NOVEL_URL = /\/products\/books\/novel-456$/

function isRecord(value: object): value is Record<string, unknown> {
  const prototype: unknown = Object.getPrototypeOf(value)
  return prototype === Object.prototype || prototype === null
}

function findRequestDataIdInRscValue(value: unknown): string | undefined {
  if (Array.isArray(value)) {
    for (const item of value) {
      const id = findRequestDataIdInRscValue(item)
      if (id != null) return id
    }
    return undefined
  }

  if (value == null || typeof value !== 'object' || !isRecord(value)) return undefined

  const children = value.children
  if (
    value['data-testid'] === 'request-data-id' &&
    (typeof children === 'number' || typeof children === 'string')
  ) {
    return String(children)
  }

  for (const item of Object.values(value)) {
    const id = findRequestDataIdInRscValue(item)
    if (id != null) return id
  }

  return undefined
}

function findRequestDataIdInRscPayload(payload: string): string | undefined {
  for (const row of payload.split(/\r?\n/)) {
    const separator = row.indexOf(':')
    if (separator < 0) continue

    try {
      const value: unknown = JSON.parse(row.slice(separator + 1))
      const id = findRequestDataIdInRscValue(value)
      if (id != null) return id
    } catch {
      // Flight payloads can include non-JSON rows that do not carry page props.
    }
  }

  return undefined
}

test.describe('Dynamic Routes', () => {
  test.describe('Single Dynamic Segment [slug]', () => {
    test('streams getData props into the page and metadata', async ({ request }) => {
      const response = await request.get('/get-data-streaming/article')
      const body = await response.text()

      expect(response.status()).toBe(200)
      expect(response.headers()['x-render-mode']).toBe('streaming')
      expect(body).toMatch(/<title[^>]*>Streaming data stream-article<\/title>/)
      expect(body).toContain('data-testid="streaming-data">stream-article</p>')
    })

    test('honors notFound with invalid getData props', async ({ request }) => {
      const url = `/get-data-props/article?getDataFailure=notfound-array&case=${Date.now()}-${Math.random()}`
      const response = await request.get(url)

      expect(response.status()).toBe(404)
      expect(await response.text()).not.toContain('data-testid="request-data-id"')
    })

    test('keeps generated metadata distinct for identical getData props', async ({ request }) => {
      const cacheCase = `metadata-cache-${Date.now()}-${Math.random()}`
      const first = await request.get(`/get-data-props/metadata-cache?case=${cacheCase}`)
      const second = await request.get(`/get-data-props/metadata-%63ache?case=${cacheCase}`)

      expect(first.status()).toBe(200)
      expect(second.status()).toBe(200)
      expect(first.headers()['x-cache']).toBe('MISS')
      expect(second.headers()['x-cache']).toBe('MISS')
      const titlePattern = /<title[^>]*>Request data 42 version (\d+)<\/title>/
      const firstVersion = titlePattern.exec(await first.text())?.[1]
      const secondVersion = titlePattern.exec(await second.text())?.[1]
      expect(firstVersion).toBeDefined()
      expect(secondVersion).toBeDefined()
      expect(secondVersion).not.toBe(firstVersion)
    })

    test('does not share cached layout HTML between concurrent requests with getData props', async ({
      request,
    }) => {
      const cacheCase = `layout-cache-${Date.now()}-${Math.random()}`
      const primeUrl = `/get-data-props/article?case=${cacheCase}`
      const primeResponse = await request.get(primeUrl)
      const primeBody = await primeResponse.text()
      const primeDataId = /data-testid="request-data-id">(\d+)</.exec(primeBody)?.[1]
      expect(primeResponse.status()).toBe(200)
      expect(primeResponse.headers()['x-cache']).toBe('MISS')
      expect(primeDataId).toBeDefined()
      expect(primeBody).toMatch(new RegExp(`<title[^>]*>Request data ${primeDataId}</title>`))

      const [firstResponse, secondResponse] = await Promise.all([
        request.get(`/get-data-props/%61rticle?case=${cacheCase}`),
        request.get(`/get-data-props/art%69cle?case=${cacheCase}`),
      ])
      const [firstBody, secondBody] = await Promise.all([
        firstResponse.text(),
        secondResponse.text(),
      ])
      expect(firstResponse.status()).toBe(200)
      expect(secondResponse.status()).toBe(200)
      expect(firstResponse.headers()['x-cache']).toBe('MISS')
      expect(secondResponse.headers()['x-cache']).toBe('MISS')

      const dataIds = [firstBody, secondBody].map(
        body => /data-testid="request-data-id">(\d+)</.exec(body)?.[1],
      )
      expect(dataIds[0]).toBeDefined()
      expect(dataIds[1]).toBeDefined()
      expect(new Set(dataIds).size).toBe(2)

      for (const [body, dataId] of [
        [firstBody, dataIds[0]],
        [secondBody, dataIds[1]],
      ]) {
        expect(body).toMatch(new RegExp(`<title[^>]*>Request data ${dataId}</title>`))
      }

      expect(dataIds).not.toContain(primeDataId)

      const cacheHit = await request.get(primeUrl)
      expect(cacheHit.status()).toBe(200)
      expect(cacheHit.headers()['x-cache']).toBe('HIT')
      expect(await cacheHit.text()).toBe(primeBody)
    })

    test('shares getData props with metadata and render for concurrent requests to the same URL', async ({
      request,
    }) => {
      const url = `/get-data-props/article?case=same-url-${Date.now()}-${Math.random()}`
      const [firstResponse, secondResponse] = await Promise.all([
        request.get(url),
        request.get(url),
      ])
      const [firstBody, secondBody] = await Promise.all([
        firstResponse.text(),
        secondResponse.text(),
      ])
      const dataIds = [firstBody, secondBody].map(
        body => /data-testid="request-data-id">(\d+)</.exec(body)?.[1],
      )

      expect(firstResponse.status()).toBe(200)
      expect(secondResponse.status()).toBe(200)
      expect(dataIds[0]).toBeDefined()
      expect(dataIds[1]).toBeDefined()
      expect(new Set(dataIds).size).toBe(2)

      for (const [body, dataId] of [
        [firstBody, dataIds[0]],
        [secondBody, dataIds[1]],
      ]) {
        expect(body).toMatch(new RegExp(`<title[^>]*>Request data ${dataId}</title>`))
      }
    })

    test('retains getData props after an action refresh', async ({ page }) => {
      await page.goto('/get-data-props/action-refresh')
      const requestData = page.getByTestId('request-data-id')
      const originalId = (await requestData.textContent()) ?? ''

      expect(originalId).toMatch(/^\d+$/)
      await page.evaluate(() => Reflect.set(window, '__actionRefreshDocument', true))
      let actionPayload = ''
      await page.route('**/get-data-props/action-refresh*', async route => {
        if (route.request().method() !== 'POST') {
          await route.fallback()
          return
        }
        const response = await route.fetch()
        actionPayload = await response.text()
        await route.fulfill({ response })
      })
      const actionResponse = await submitAndWaitForAction(page, '[data-testid="refresh-get-data"]')
      expect(actionResponse.headers()['content-type']).toContain('text/x-component')
      expect(actionResponse.headers()['x-action-revalidated']).toBe('2')
      expect(actionResponse.headers()['x-action-revalidated-path']).toBe(
        '/get-data-props/action-refresh',
      )
      const refreshedId = findRequestDataIdInRscPayload(actionPayload)

      expect(refreshedId).toBeDefined()
      expect(refreshedId).not.toBe(originalId)
      if (refreshedId == null)
        throw new Error('Action refresh payload did not contain getData props')
      await expect(requestData).toHaveText(refreshedId)
      expect(
        await page.evaluate(() => Reflect.get(window, '__actionRefreshDocument') === true),
      ).toBe(true)
    })

    test.describe('getData props', () => {
      test.beforeAll(async () => {
        await waitForCacheWarmup()
      })

      test('does not cache a getData throw or invalid props', async ({ request }) => {
        for (const failure of ['throw', 'array']) {
          const url = `/get-data-props/article?getDataFailure=${failure}&case=${Date.now()}-${Math.random()}`
          const firstResponse = await request.get(url)
          const firstBody = await firstResponse.text()
          const secondResponse = await request.get(url)
          const secondBody = await secondResponse.text()

          expect(firstResponse.status()).toBe(200)
          expect(secondResponse.status()).toBe(200)
          expect(firstResponse.headers()['cache-control']).toBe('no-store')
          expect(secondResponse.headers()['cache-control']).toBe('no-store')
          expect(firstResponse.headers()['x-cache']).not.toBe('HIT')
          expect(secondResponse.headers()['x-cache']).not.toBe('HIT')
          expect(/data-testid="request-data-id">\d+</.test(firstBody)).toBe(false)
          expect(/data-testid="request-data-id">\d+</.test(secondBody)).toBe(false)

          const rscResponse = await request.get(url, { headers: { Accept: 'text/x-component' } })
          expect(rscResponse.status()).toBe(200)
          expect(rscResponse.headers()['cache-control']).toBe('no-store')
        }
      })

      test('serves a cached response when getData fails on the next request', async ({
        request,
      }) => {
        const cacheCase = `second-call-${Date.now()}-${Math.random()}`
        const url = `/get-data-props/article?getDataFailure=second-call&case=${cacheCase}`
        const firstResponse = await request.get(url)
        const firstBody = await firstResponse.text()
        const secondResponse = await request.get(url)
        const secondBody = await secondResponse.text()

        expect(firstResponse.status()).toBe(200)
        expect(firstResponse.headers()['x-cache']).toBe('MISS')
        expect(/data-testid="request-data-id">\d+</.test(firstBody)).toBe(true)
        expect(secondResponse.status()).toBe(200)
        expect(secondResponse.headers()['x-cache']).toBe('HIT')
        expect(secondBody).toBe(firstBody)
      })

      test('returns the fallback shell when the first render fails without a cache entry', async ({
        request,
      }) => {
        const slug = `render-first-${Date.now()}-${Math.random()}`
        const url = `/get-data-props/${slug}?getDataFailure=render-first-call`
        const response = await request.get(url)
        const body = await response.text()

        expect(response.status()).toBe(200)
        expect(response.headers()['x-cache']).not.toBe('HIT')
        expect(body).toContain('<!DOCTYPE html>')
        expect(body).toContain('<body></body>')
        expect(body).not.toContain('data-testid="request-data-id"')
      })

      test('getData props render failure serves a max-age-only cached response', async ({
        request,
      }) => {
        const cacheCase = `render-second-call-${Date.now()}-${Math.random()}`
        const url = `/get-data-props/max-age-only?getDataFailure=render-second-call&case=${cacheCase}`
        const firstResponse = await request.get(url)
        const firstBody = await firstResponse.text()
        const secondResponse = await request.get(url)
        const secondBody = await secondResponse.text()

        expect(firstResponse.status()).toBe(200)
        expect(firstResponse.headers()['x-cache']).toBe('MISS')
        expect(firstResponse.headers()['cache-control']).toBe('max-age=3600')
        expect(/data-testid="request-data-id">\d+</.test(firstBody)).toBe(true)
        expect(secondResponse.status()).toBe(200)
        expect(secondResponse.headers()['x-cache']).toBe('HIT')
        expect(secondBody).toBe(firstBody)

        const callCountResponse = await request.get(
          `/get-data-props/max-age-only?getDataFailure=read-render-call-count&case=${cacheCase}`,
        )
        expect(callCountResponse.status()).toBe(200)
        expect(await callCountResponse.text()).toContain('data-testid="request-data-id">2</p>')

        const pageCallCountResponse = await request.get(
          `/get-data-props/max-age-only?getDataFailure=read-page-call-count&case=${cacheCase}`,
        )
        expect(pageCallCountResponse.status()).toBe(200)
        expect(await pageCallCountResponse.text()).toContain('data-testid="page-call-count">2</p>')
      })

      test('returns the fallback shell on a cold private render failure', async ({ request }) => {
        const cacheCase = `private-render-second-call-${Date.now()}-${Math.random()}`
        const url = `/get-data-props/private-fallback?getDataFailure=render-second-call&case=${cacheCase}`
        const firstResponse = await request.get(url, { headers: { 'X-Session': 'alice' } })
        const firstBody = await firstResponse.text()
        const secondResponse = await request.get(url, { headers: { 'X-Session': 'bob' } })
        const secondBody = await secondResponse.text()

        expect(firstResponse.status()).toBe(200)
        expect(firstResponse.headers()['x-cache']).toBe('MISS')
        expect(firstResponse.headers()['cache-control']).toBe('private, max-age=3600')
        expect(firstBody).toContain('data-testid="request-data-id"')
        expect(secondResponse.status()).toBe(200)
        expect(secondResponse.headers()['x-cache']).not.toBe('HIT')
        expect(secondBody).toContain('<body></body>')

        const pageCallCountResponse = await request.get(
          `/get-data-props/article?getDataFailure=read-page-call-count&case=${cacheCase}`,
        )
        expect(pageCallCountResponse.status()).toBe(200)
        expect(await pageCallCountResponse.text()).toContain('data-testid="page-call-count">2</p>')
      })

      test('returns an uncached 404 when rendering calls notFound after a cached response', async ({
        request,
      }) => {
        const cacheCase = `render-notfound-second-call-${Date.now()}-${Math.random()}`
        const url = `/get-data-props/article?getDataFailure=render-notfound-second-call&case=${cacheCase}`
        const firstResponse = await request.get(url)
        const secondResponse = await request.get(url)
        const secondBody = await secondResponse.text()

        expect(firstResponse.status()).toBe(200)
        expect(firstResponse.headers()['x-cache']).toBe('MISS')
        expect(secondResponse.status()).toBe(404)
        expect(secondResponse.headers()['x-cache']).not.toBe('HIT')
        expect(secondBody).toContain('data-testid="not-found-page"')

        const pageCallCountResponse = await request.get(
          `/get-data-props/article?getDataFailure=read-page-call-count&case=${cacheCase}`,
        )
        expect(await pageCallCountResponse.text()).toContain('data-testid="page-call-count">2</p>')
      })

      test('does not reuse cached HTML when the failed page reads request data', async ({
        request,
      }) => {
        const cacheCase = `request-page-render-${Date.now()}-${Math.random()}`
        const url = `/get-data-props/article?getDataFailure=page-request-data-render-second-call&case=${cacheCase}`
        const firstResponse = await request.get(url)
        const firstBody = await firstResponse.text()
        const secondResponse = await request.get(url, { headers: { 'X-Session': 'bob' } })
        const secondBody = await secondResponse.text()

        expect(firstResponse.status()).toBe(200)
        expect(firstResponse.headers()['x-cache']).toBe('MISS')
        expect(secondResponse.status()).toBe(200)
        expect(secondResponse.headers()['cache-control']).toBe('no-store')
        expect(secondResponse.headers()['x-cache']).not.toBe('HIT')
        expect(secondBody).not.toBe(firstBody)

        const pageCallCountResponse = await request.get(
          `/get-data-props/article?getDataFailure=read-page-call-count&case=${cacheCase}`,
        )
        expect(await pageCallCountResponse.text()).toContain('data-testid="page-call-count">2</p>')
      })

      test('does not serve a cached response when the failed render marks it unavailable', async ({
        request,
      }) => {
        const cacheCase = `unavailable-render-${Date.now()}-${Math.random()}`
        const url = `/get-data-props/article?getDataFailure=unavailable-render-second-call&case=${cacheCase}`
        const firstResponse = await request.get(url)
        const firstBody = await firstResponse.text()
        const secondResponse = await request.get(url)
        const secondBody = await secondResponse.text()

        expect(firstResponse.status()).toBe(200)
        expect(firstResponse.headers()['x-cache']).toBe('MISS')
        expect(firstBody).toContain('data-testid="request-data-id"')
        expect(secondResponse.status()).toBe(503)
        expect(secondResponse.headers()['cache-control']).toBe('no-store')
        expect(secondResponse.headers()['x-cache']).not.toBe('HIT')
        expect(secondBody).not.toBe(firstBody)
      })

      test('keeps a streaming loading route uncached after a render failure', async ({
        request,
      }) => {
        const url = `/get-data-render-loading/article?case=loading-${Date.now()}-${Math.random()}`
        const firstResponse = await request.get(url)
        const secondResponse = await request.get(url)

        expect(firstResponse.status()).toBe(200)
        expect(firstResponse.headers()['x-render-mode']).toBe('streaming')
        expect(firstResponse.headers()['x-cache']).not.toBe('HIT')
        expect(secondResponse.status()).toBe(200)
        expect(secondResponse.headers()['x-render-mode']).toBe('streaming')
        expect(secondResponse.headers()['x-cache']).not.toBe('HIT')
      })

      test('serves a public warmup response after a render failure', async ({
        request,
      }, testInfo) => {
        test.skip(
          testInfo.project.name !== 'Desktop Chrome',
          'warmup counter is shared by projects',
        )
        const url = '/get-data-props/public-warmup-fallback'
        const resetResponse = await request.get(`${url}?getDataFailure=reset-warmup-fallback-count`)
        expect(resetResponse.status()).toBe(200)
        const firstResponse = await request.get(url)
        const firstBody = await firstResponse.text()
        const secondResponse = await request.get(url)

        expect(firstResponse.status()).toBe(200)
        expect(firstResponse.headers()['x-cache']).toBe('HIT')
        expect(firstResponse.headers()['cache-control']).toBe('public, max-age=3600')
        expect(secondResponse.status()).toBe(200)
        expect(secondResponse.headers()['x-cache']).toBe('HIT')
        expect(secondResponse.headers().vary.toLowerCase()).toContain('accept-encoding')
        expect(await secondResponse.text()).toBe(firstBody)

        const pageCallCountResponse = await request.get(
          `${url}?getDataFailure=read-warmup-page-call-count`,
        )
        const pageCallCount = Number(
          /data-testid="page-call-count">(\d+)</.exec(await pageCallCountResponse.text())?.[1],
        )
        expect(pageCallCountResponse.status()).toBe(200)
        expect(pageCallCount).toBeGreaterThan(0)
      })

      test('returns the fallback shell on a cold private render failure after warmup', async ({
        request,
      }, testInfo) => {
        test.skip(
          testInfo.project.name !== 'Desktop Chrome',
          'warmup counter is shared by projects',
        )
        const url = '/get-data-props/private-warmup-fallback'
        const resetResponse = await request.get(`${url}?getDataFailure=reset-warmup-fallback-count`)
        expect(resetResponse.status()).toBe(200)
        const firstResponse = await request.get(url)
        const firstBody = await firstResponse.text()
        const secondResponse = await request.get(url)

        expect(firstResponse.status()).toBe(200)
        expect(firstResponse.headers()['x-cache']).toBe('MISS')
        expect(firstResponse.headers()['cache-control']).toBe('private, max-age=3600')
        expect(firstBody).toContain('data-testid="request-data-id"')
        expect(secondResponse.status()).toBe(200)
        expect(secondResponse.headers()['x-cache']).not.toBe('HIT')
        expect(await secondResponse.text()).toContain('<body></body>')

        const pageCallCountResponse = await request.get(
          `${url}?getDataFailure=read-warmup-page-call-count`,
        )
        const pageCallCount = Number(
          /data-testid="page-call-count">(\d+)</.exec(await pageCallCountResponse.text())?.[1],
        )
        expect(pageCallCountResponse.status()).toBe(200)
        expect(pageCallCount).toBeGreaterThan(0)
      })

      test('returns an uncached 404 when getData props remove a cached page', async ({
        request,
      }) => {
        const cacheCase = `removed-${Date.now()}-${Math.random()}`
        const url = `/get-data-props/article?getDataFailure=second-notfound&case=${cacheCase}`
        const first = await request.get(url)
        const etag = first.headers().etag

        expect(first.status()).toBe(200)
        expect(first.headers()['x-cache']).toBe('MISS')
        expect(etag).toBeDefined()
        if (!etag) throw new Error('Cached page did not return an ETag')

        const removed = await request.get(url, { headers: { 'If-None-Match': etag } })
        expect(removed.status()).toBe(404)
        expect(removed.headers()['cache-control']).toBe('no-store')
        expect(removed.headers()['x-cache']).not.toBe('HIT')
        expect(await removed.text()).toContain('data-testid="not-found-page"')

        const navigation = await request.get(url, { headers: { Accept: 'text/x-component' } })
        expect(navigation.status()).toBe(404)
        expect(navigation.headers()['cache-control']).toBe('no-store')
        expect(navigation.headers()['x-cache']).not.toBe('HIT')
      })
    })

    test('should render dynamic route with slug parameter', async ({ page }) => {
      await page.goto('/blog/hello-world')

      await expect(page.locator('h1')).toContainText('Blog Post: hello-world')
      await expect(page.locator('[data-testid="slug-value"]')).toHaveText('hello-world')
    })

    test('should handle different slug values', async ({ page }) => {
      await page.goto('/blog/typescript-tips')

      await expect(page.locator('h1')).toContainText('Blog Post: typescript-tips')
      await expect(page.locator('[data-testid="slug-value"]')).toHaveText('typescript-tips')
    })

    test('should handle slugs with special characters', async ({ page }) => {
      await page.goto('/blog/my-post-2024')

      await expect(page.locator('[data-testid="slug-value"]')).toHaveText('my-post-2024')
    })

    test('should update metadata based on slug', async ({ page }) => {
      await page.goto('/blog/hello-world')

      const title = await page.title()
      expect(title).toContain('hello-world')
    })

    test('should navigate between different slugs', async ({ page }) => {
      await page.goto('/blog')
      await page.click('a[href="/blog/hello-world"]')

      await expect(page).toHaveURL(BLOG_HELLO_WORLD_URL)
      await expect(page.locator('[data-testid="slug-value"]')).toHaveText('hello-world')

      await page.click('a[href="/blog"]')
      await page.click('a[href="/blog/typescript-tips"]')

      await expect(page).toHaveURL(BLOG_TYPESCRIPT_TIPS_URL)
      await expect(page.locator('[data-testid="slug-value"]')).toHaveText('typescript-tips')
    })
  })

  test.describe('Multiple Dynamic Segments [category]/[id]', () => {
    test('should render route with multiple dynamic segments', async ({ page }) => {
      await page.goto('/products/electronics/laptop-123')

      await expect(page.locator('h1')).toContainText('Product laptop-123')
      await expect(page.locator('[data-testid="category-value"]')).toHaveText('electronics')
      await expect(page.locator('[data-testid="id-value"]')).toHaveText('laptop-123')
    })

    test('should handle different category and id combinations', async ({ page }) => {
      await page.goto('/products/books/novel-456')

      await expect(page.locator('[data-testid="category-value"]')).toHaveText('books')
      await expect(page.locator('[data-testid="id-value"]')).toHaveText('novel-456')
    })

    test('should update metadata with both params', async ({ page }) => {
      await page.goto('/products/electronics/laptop-123')

      const title = await page.title()
      expect(title).toContain('electronics')
      expect(title).toContain('laptop-123')
    })

    test('should navigate between different param combinations', async ({ page }) => {
      await page.goto('/products')
      await page.click('a[href="/products/electronics/laptop-123"]')

      await expect(page).toHaveURL(PRODUCTS_ELECTRONICS_LAPTOP_URL)
      await expect(page.locator('[data-testid="category-value"]')).toHaveText('electronics')

      await page.click('a[href="/products"]')
      await page.click('a[href="/products/books/novel-456"]')

      await expect(page).toHaveURL(PRODUCTS_BOOKS_NOVEL_URL)
      await expect(page.locator('[data-testid="category-value"]')).toHaveText('books')
    })
  })

  test.describe('Catch-All Routes [...path]', () => {
    test('should render catch-all route with single segment', async ({ page }) => {
      await page.goto('/docs/introduction')

      await expect(page.locator('h1')).toContainText('Docs: introduction')
      await expect(page.locator('[data-testid="path-length"]')).toHaveText('1')
      await expect(page.locator('[data-testid="segment-0"]')).toHaveText('introduction')
    })

    test('should render catch-all route with multiple segments', async ({ page }) => {
      await page.goto('/docs/getting-started/installation')

      await expect(page.locator('h1')).toContainText('Docs: getting-started/installation')
      await expect(page.locator('[data-testid="path-length"]')).toHaveText('2')
      await expect(page.locator('[data-testid="segment-0"]')).toHaveText('getting-started')
      await expect(page.locator('[data-testid="segment-1"]')).toHaveText('installation')
    })

    test('should render catch-all route with deeply nested path', async ({ page }) => {
      await page.goto('/docs/api/components/button/props')

      await expect(page.locator('h1')).toContainText('Docs: api/components/button/props')
      await expect(page.locator('[data-testid="path-length"]')).toHaveText('4')
      await expect(page.locator('[data-testid="segment-0"]')).toHaveText('api')
      await expect(page.locator('[data-testid="segment-1"]')).toHaveText('components')
      await expect(page.locator('[data-testid="segment-2"]')).toHaveText('button')
      await expect(page.locator('[data-testid="segment-3"]')).toHaveText('props')
    })

    test('should handle catch-all with special characters', async ({ page }) => {
      await page.goto('/docs/v2.0/api-reference')

      await expect(page.locator('[data-testid="segment-0"]')).toHaveText('v2.0')
      await expect(page.locator('[data-testid="segment-1"]')).toHaveText('api-reference')
    })

    test('should update metadata with full path', async ({ page }) => {
      await page.goto('/docs/getting-started/installation')

      const title = await page.title()
      expect(title).toContain('getting-started/installation')
    })
  })

  test.describe('Optional Catch-All Routes [[...categories]]', () => {
    test('should render optional catch-all without params', async ({ page }) => {
      await page.goto('/shop')

      await expect(page.locator('h1')).toContainText('Shop')
      await expect(page.locator('[data-testid="no-categories"]')).toBeVisible()
      await expect(page.locator('[data-testid="categories-length"]')).toHaveText('0')
    })

    test('should render optional catch-all with single category', async ({ page }) => {
      await page.goto('/shop/electronics')

      await expect(page.locator('h1')).toContainText('Shop: electronics')
      await expect(page.locator('[data-testid="categories-length"]')).toHaveText('1')
      await expect(page.locator('[data-testid="category-0"]')).toHaveText('electronics')
    })

    test('should render optional catch-all with multiple categories', async ({ page }) => {
      await page.goto('/shop/electronics/laptops')

      await expect(page.locator('h1')).toContainText('Shop: electronics > laptops')
      await expect(page.locator('[data-testid="categories-length"]')).toHaveText('2')
      await expect(page.locator('[data-testid="category-0"]')).toHaveText('electronics')
      await expect(page.locator('[data-testid="category-1"]')).toHaveText('laptops')
    })

    test('should render optional catch-all with deeply nested categories', async ({ page }) => {
      await page.goto('/shop/electronics/computers/laptops/gaming')

      await expect(page.locator('[data-testid="categories-length"]')).toHaveText('4')
      await expect(page.locator('[data-testid="category-0"]')).toHaveText('electronics')
      await expect(page.locator('[data-testid="category-1"]')).toHaveText('computers')
      await expect(page.locator('[data-testid="category-2"]')).toHaveText('laptops')
      await expect(page.locator('[data-testid="category-3"]')).toHaveText('gaming')
    })

    test('should update metadata for optional catch-all', async ({ page }) => {
      await page.goto('/shop/electronics/laptops')

      const title = await page.title()
      expect(title).toContain('electronics')
      expect(title).toContain('laptops')
    })

    test('should navigate between optional catch-all states', async ({ page }) => {
      await page.goto('/shop')
      await expect(page.locator('[data-testid="no-categories"]')).toBeVisible()

      await page.goto('/shop/electronics')
      await expect(page.locator('[data-testid="categories-length"]')).toHaveText('1')

      await page.goto('/shop/electronics/laptops')
      await expect(page.locator('[data-testid="categories-length"]')).toHaveText('2')

      await page.goto('/shop')
      await expect(page.locator('[data-testid="no-categories"]')).toBeVisible()
    })
  })

  test.describe('URL Encoding and Special Cases', () => {
    test('should handle URL-encoded characters in dynamic segments', async ({ page }) => {
      await page.goto('/blog/hello%20world')

      await expect(page.locator('[data-testid="slug-value"]')).toHaveText('hello world')
    })

    test('should handle hyphens and underscores', async ({ page }) => {
      await page.goto('/blog/my-awesome_post')

      await expect(page.locator('[data-testid="slug-value"]')).toHaveText('my-awesome_post')
    })

    test('should handle numeric slugs', async ({ page }) => {
      await page.goto('/blog/12345')

      await expect(page.locator('[data-testid="slug-value"]')).toHaveText('12345')
    })

    test('should handle mixed case slugs', async ({ page }) => {
      await page.goto('/blog/MyBlogPost')

      await expect(page.locator('[data-testid="slug-value"]')).toHaveText('MyBlogPost')
    })
  })

  test.describe('Navigation and State', () => {
    test('should preserve params during client-side navigation', async ({ page }) => {
      await page.goto('/blog')
      await page.waitForLoadState('networkidle')

      await page.click('a[href="/blog/hello-world"]')
      await page.waitForLoadState('networkidle')

      await expect(page).toHaveURL(BLOG_HELLO_WORLD_URL)
      await expect(page.locator('[data-testid="slug-value"]')).toHaveText('hello-world')
    })

    test('should handle back/forward navigation with dynamic routes', async ({ page }) => {
      await page.goto('/blog/hello-world')
      await page.waitForLoadState('networkidle')

      await page.goto('/blog/typescript-tips')
      await page.waitForLoadState('networkidle')

      await page.goBack()
      await expect(page).toHaveURL(BLOG_HELLO_WORLD_URL)
      await expect(page.locator('[data-testid="slug-value"]')).toHaveText('hello-world')

      await page.goForward()
      await expect(page).toHaveURL(BLOG_TYPESCRIPT_TIPS_URL)
      await expect(page.locator('[data-testid="slug-value"]')).toHaveText('typescript-tips')
    })

    test('should reload dynamic route correctly', async ({ page }) => {
      await page.goto('/blog/hello-world')
      await page.waitForLoadState('networkidle')

      await page.reload()
      await page.waitForLoadState('networkidle')

      await expect(page.locator('[data-testid="slug-value"]')).toHaveText('hello-world')
    })
  })

  test.describe('Error Cases', () => {
    test('should handle empty catch-all gracefully', async ({ page }) => {
      const response = await page.goto('/docs/')
      expect(response?.status()).toBe(404)
    })

    test('should handle trailing slashes', async ({ page }) => {
      await page.goto('/blog/hello-world/')

      await expect(page.locator('h1')).toBeVisible()
    })
  })
})
