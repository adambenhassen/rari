import { randomUUID } from 'node:crypto'
import { expect, test } from '@playwright/test'
import { URL_PATTERNS } from './shared/constants'

test.describe('Smoke Tests', () => {
  test('homepage loads successfully', async ({ page }) => {
    await page.goto('/')
    await expect(page.locator('h1')).toBeVisible()
    await expect(page).toHaveURL(URL_PATTERNS.HOME)
  })

  test('about page loads successfully', async ({ page }) => {
    await page.goto('/about')
    await expect(page.locator('h1')).toBeVisible()
    await expect(page).toHaveURL(URL_PATTERNS.ABOUT)
  })

  test('nested page loads successfully', async ({ page }) => {
    await page.goto('/nested')
    await expect(page.locator('h1')).toBeVisible()
    await expect(page).toHaveURL(URL_PATTERNS.NESTED)
  })

  test('deep nested page loads successfully', async ({ page }) => {
    await page.goto('/nested/deep')
    await expect(page.locator('h1')).toBeVisible()
    await expect(page).toHaveURL(URL_PATTERNS.NESTED_DEEP)
  })

  test('fetch cache ignores named headers and forwards them upstream', async ({ page }) => {
    const testId = randomUUID()
    const result = page.getByTestId('fetch-cache-ignore-headers')

    await page.goto(`/fetch-cache-ignore-headers-test/${testId}/first`)
    await expect(result).toHaveAttribute('data-count', '1')
    await expect(result).toHaveAttribute('data-concurrent-count', '1')
    const timestamp = await result.getAttribute('data-timestamp')
    const signature = await result.getAttribute('data-signature')
    expect(timestamp).toBeTruthy()
    expect(signature).toBeTruthy()
    await expect(result).toHaveAttribute('data-concurrent-timestamp', timestamp ?? '')
    await expect(result).toHaveAttribute('data-concurrent-signature', signature ?? '')

    await page.goto(`/fetch-cache-ignore-headers-test/${testId}/second`)
    await expect(result).toHaveAttribute('data-count', '1')
    await expect(result).toHaveAttribute('data-concurrent-count', '1')
    await expect(result).toHaveAttribute('data-timestamp', timestamp ?? '')
    await expect(result).toHaveAttribute('data-signature', signature ?? '')
    await expect(result).toHaveAttribute('data-concurrent-timestamp', timestamp ?? '')
    await expect(result).toHaveAttribute('data-concurrent-signature', signature ?? '')
  })

  test('fetch cache separates opted-in and unopted ignore policies', async ({ page }) => {
    const testId = randomUUID()
    const result = page.getByTestId('fetch-cache-ignore-policy')

    await page.goto(`/fetch-cache-ignore-policy-test/${testId}`)

    const optedInCount = await result.getAttribute('data-opted-in-count')
    const unoptedCount = await result.getAttribute('data-unopted-count')
    expect([optedInCount, unoptedCount].sort((a, b) => (a ?? '').localeCompare(b ?? ''))).toEqual([
      '1',
      '2',
    ])
  })

  test('fetch cache keeps identity headers keyed when they are listed to ignore', async ({
    page,
  }) => {
    const testId = randomUUID()
    const result = page.getByTestId('fetch-cache-ignore-identity-headers')

    await page.goto(`/fetch-cache-ignore-identity-headers-test/${testId}`)

    const userACount = await result.getAttribute('data-user-a-count')
    const userBCount = await result.getAttribute('data-user-b-count')
    expect([userACount, userBCount].sort((a, b) => (a ?? '').localeCompare(b ?? ''))).toEqual([
      '1',
      '2',
    ])
    await expect(result).toHaveAttribute('data-user-a-authorization', 'Bearer user-a')
    await expect(result).toHaveAttribute('data-user-a-cookie', 'session=user-a')
    await expect(result).toHaveAttribute('data-user-b-authorization', 'Bearer user-b')
    await expect(result).toHaveAttribute('data-user-b-cookie', 'session=user-b')
  })

  test('navigation links are present', async ({ page }) => {
    await page.goto('/')
    await expect(page.locator('nav a[href="/about"]').first()).toBeVisible()
    await expect(page.locator('nav a[href="/nested"]').first()).toBeVisible()
  })

  test('can navigate from home to about', async ({ page }) => {
    await page.goto('/')

    await page.getByRole('link', { name: 'About Page' }).click()
    await expect(page).toHaveURL(URL_PATTERNS.ABOUT)
  })
})
