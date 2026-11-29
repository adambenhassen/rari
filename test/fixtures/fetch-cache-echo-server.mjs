import { createServer } from 'node:http'

const port = Number(process.env.FETCH_CACHE_ECHO_PORT ?? '3100')
/** @type {Map<string, number>} */
const requestsByTest = new Map()

const server = createServer((request, response) => {
  const url = new URL(request.url ?? '/', `http://localhost:${port}`)
  if (url.pathname === '/health') {
    response.writeHead(200).end('ok')
    return
  }

  const testId = url.searchParams.get('test') ?? ''
  const count = (requestsByTest.get(testId) ?? 0) + 1
  requestsByTest.set(testId, count)

  response.writeHead(200, {
    'Cache-Control': 'no-store',
    'Content-Type': 'application/json',
  })
  response.end(
    JSON.stringify({
      count,
      timestamp: request.headers['x-timestamp'] ?? '',
      signature: request.headers['x-signature'] ?? '',
      authorization: request.headers.authorization ?? '',
      cookie: request.headers.cookie ?? '',
    }),
  )
})

server.listen(port, '127.0.0.1')
