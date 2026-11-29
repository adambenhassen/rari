const requestsByTest = new Map<string, number>()

export function GET(request: Request) {
  const testId = new URL(request.url).searchParams.get('test') ?? ''
  const count = (requestsByTest.get(testId) ?? 0) + 1
  requestsByTest.set(testId, count)

  return Response.json(
    {
      count,
      timestamp: request.headers.get('x-timestamp') ?? '',
      signature: request.headers.get('x-signature') ?? '',
      authorization: request.headers.get('authorization') ?? '',
      cookie: request.headers.get('cookie') ?? '',
    },
    {
      headers: { 'Cache-Control': 'no-store' },
    },
  )
}
