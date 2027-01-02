import type { RariRequest } from 'rari'
import { RariResponse } from 'rari'

/**
 * The server applies this matcher before calling in, so no other fixture route runs the proxy
 * or waits for a JS runtime.
 */
export const config = {
  matcher: ['/proxy-p', '/old'],
}

// The executor checks the matcher again with URLPattern, which rari's runtime does not
// provide. The server has already matched, so the stand-in accepts whatever reaches it.
if (!Reflect.has(globalThis, 'URLPattern')) {
  Reflect.set(
    globalThis,
    'URLPattern',
    class {
      exec() {
        return {}
      }
    },
  )
}

export function proxy(request: RariRequest) {
  // Holds the runtime past a short pool timeout, so the test can make the pool rebuild its slot.
  const deadline = Date.now() + Number(request.headers.get('x-proxy-hold-ms') ?? 0)
  while (Date.now() < deadline) {
    // Busy on purpose: the isolate must not answer the heal probe.
  }
  if (request.headers.get('x-proxy-throw') === '1') {
    throw new Error('fixture proxy failure')
  }
  if (new URL(request.url).pathname === '/old') {
    return RariResponse.redirect(new URL('/new', request.url))
  }
  // Stands in for a session: the test names the user whose page this request is rewritten to.
  const user = request.headers.get('x-proxy-rewrite')
  const response =
    user != null && user !== ''
      ? RariResponse.rewrite(new URL(`/proxy-p?u=${user}`, request.url))
      : RariResponse.next()
  const privacy = request.headers.get('x-proxy-private')
  if (privacy === '1') response.headers.set('Cache-Control', 'private, max-age=60')
  // Appended fields arrive joined, which puts `private` inside what reads as a quoted string.
  if (privacy === 'appended') {
    for (const value of ['ext="a', 'private', 'b"']) response.headers.append('Cache-Control', value)
  }
  // A comma inside a quoted string is still one field, and a shareable one.
  if (privacy === 'quoted') response.headers.set('Cache-Control', 'public, max-age=60, ext="a, b"')
  return response
}
