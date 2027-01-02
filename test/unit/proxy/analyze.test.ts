import { readFileSync } from 'node:fs'
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import { analyzeProxySource, buildProxyManifest } from '@rari/proxy/build/analyze'
import { describe, expect, it } from 'vite-plus/test'

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../../..')

describe('analyzeProxySource', () => {
  it('extracts static redirects from the web app proxy', () => {
    const code = readFileSync(path.join(repoRoot, 'web/src/proxy.ts'), 'utf-8')
    const analysis = analyzeProxySource(code)

    expect(analysis.requiresRuntime).toBe(false)
    expect(analysis.rules).toEqual([
      {
        source: '/docs',
        type: 'redirect',
        destination: '/docs/getting-started',
        permanent: true,
      },
      {
        source: '/getting-started',
        type: 'redirect',
        destination: '/docs/getting-started',
        permanent: true,
      },
      {
        source: '/sponsors',
        type: 'redirect',
        destination: '/enterprise/sponsors',
        permanent: true,
      },
    ])
  })

  it('requires runtime for dynamic cookie and rewrite logic', () => {
    const code = readFileSync(path.join(repoRoot, 'examples/playground/src/proxy.ts'), 'utf-8')
    const analysis = analyzeProxySource(code)

    expect(analysis.requiresRuntime).toBe(true)
    expect(analysis.rules).toEqual([])
  })

  it('falls back to runtime when redirects cannot be extracted', () => {
    const code = `
      export function proxy(request) {
        const dest = '/elsewhere'
        return RariResponse.redirect(new URL(dest, request.url))
      }
    `
    expect(analyzeProxySource(code).requiresRuntime).toBe(true)
  })

  it('requires runtime for pathname-and-method conjunctions', () => {
    const code = `
      export function proxy(request) {
        if (request.rariUrl.pathname === '/admin' && request.method === 'GET')
          return RariResponse.redirect(new URL('/login', request.url), 308)
        return RariResponse.next()
      }
    `
    const analysis = analyzeProxySource(code)
    expect(analysis.requiresRuntime).toBe(true)
    expect(analysis.rules).toEqual([])
  })

  it('extracts string matcher into the analysis', () => {
    const code = `
      export const config = {
        matcher: '/dashboard/:path*',
      }

      export function proxy(request) {
        if (request.rariUrl.pathname === '/dashboard')
          return RariResponse.redirect(new URL('/app', request.url), 308)
        return RariResponse.next()
      }
    `
    const analysis = analyzeProxySource(code)
    expect(analysis.requiresRuntime).toBe(false)
    expect(analysis.matcher).toBe('/dashboard/:path*')
    expect(analysis.rules).toHaveLength(1)
  })

  it('forces runtime for object matchers', () => {
    const code = `
      export const config = {
        matcher: { source: '/admin', has: [{ type: 'header', key: 'authorization' }] },
      }

      export function proxy(request) {
        if (request.rariUrl.pathname === '/admin')
          return RariResponse.redirect(new URL('/login', request.url), 308)
        return RariResponse.next()
      }
    `
    const analysis = analyzeProxySource(code)
    expect(analysis.requiresRuntime).toBe(true)
    expect(analysis.rules).toEqual([])
  })

  it('forces runtime for matcher arrays that include objects', () => {
    const code = `
      export const config = {
        matcher: ['/api/:path*', { source: '/admin', has: [{ type: 'header', key: 'authorization' }] }],
      }

      export function proxy(request) {
        return RariResponse.next()
      }
    `
    const analysis = analyzeProxySource(code)
    expect(analysis.requiresRuntime).toBe(true)
    expect(analysis.matcher).toBeUndefined()
  })

  it('forces runtime for non-literal matcher expressions', () => {
    const code = `
      const paths = ['/api/:path*']
      export const config = { matcher: paths }

      export function proxy(request) {
        if (request.rariUrl.pathname === '/api/x')
          return RariResponse.redirect(new URL('/y', request.url), 308)
        return RariResponse.next()
      }
    `
    const analysis = analyzeProxySource(code)
    expect(analysis.requiresRuntime).toBe(true)
    expect(analysis.matcher).toBeUndefined()
    expect(analysis.rules).toEqual([])
  })

  it('resolves shorthand matcher bindings into the manifest', () => {
    const code = `
      const matcher = '/dashboard/:path*'
      export const config = { matcher }

      export function proxy(request) {
        if (request.rariUrl.pathname === '/dashboard')
          return RariResponse.redirect(new URL('/app', request.url), 308)
        return RariResponse.next()
      }
    `
    const analysis = analyzeProxySource(code)
    expect(analysis.requiresRuntime).toBe(false)
    expect(analysis.matcher).toBe('/dashboard/:path*')
    expect(analysis.rules).toHaveLength(1)
  })

  it('forces runtime for unresolved shorthand matcher bindings', () => {
    const code = `
      export const config = { matcher }

      export function proxy() {
        return RariResponse.next()
      }
    `
    const analysis = analyzeProxySource(code)
    expect(analysis.requiresRuntime).toBe(true)
    expect(analysis.matcher).toBeUndefined()
  })

  it('ignores unrelated shorthand matcher objects outside config', () => {
    const code = `
      const matcher = '/admin'
      const unrelated = { matcher }

      export const config = {}

      export function proxy(request) {
        if (request.rariUrl.pathname === '/docs')
          return RariResponse.redirect(new URL('/docs/getting-started', request.url), 308)
        return RariResponse.next()
      }
    `
    const analysis = analyzeProxySource(code)
    expect(analysis.requiresRuntime).toBe(false)
    expect(analysis.matcher).toBeUndefined()
    expect(analysis.rules).toEqual([
      {
        source: '/docs',
        type: 'redirect',
        destination: '/docs/getting-started',
        permanent: true,
      },
    ])
  })

  it('ignores braces inside regex literals when extracting config', () => {
    const code = `
      export const config = {
        pattern: /}/,
        matcher: '/dashboard/:path*',
      }

      export function proxy(request) {
        if (request.rariUrl.pathname === '/dashboard')
          return RariResponse.redirect(new URL('/app', request.url), 308)
        return RariResponse.next()
      }
    `
    const analysis = analyzeProxySource(code)
    expect(analysis.requiresRuntime).toBe(false)
    expect(analysis.matcher).toBe('/dashboard/:path*')
    expect(analysis.rules).toHaveLength(1)
  })

  it('recognizes regex literals after return when extracting config', () => {
    const code = `
      export const config = {
        test() {
          return /}/
        },
        matcher: '/dashboard/:path*',
      }

      export function proxy(request) {
        if (request.rariUrl.pathname === '/dashboard')
          return RariResponse.redirect(new URL('/app', request.url), 308)
        return RariResponse.next()
      }
    `
    const analysis = analyzeProxySource(code)
    expect(analysis.requiresRuntime).toBe(false)
    expect(analysis.matcher).toBe('/dashboard/:path*')
    expect(analysis.rules).toHaveLength(1)
  })

  it('recognizes regex literals after return when a line comment intervenes', () => {
    const code = `
      export const config = {
        test() {
          return // keep brace inside regex
          /}/
        },
        matcher: '/dashboard/:path*',
      }

      export function proxy(request) {
        if (request.rariUrl.pathname === '/dashboard')
          return RariResponse.redirect(new URL('/app', request.url), 308)
        return RariResponse.next()
      }
    `
    const analysis = analyzeProxySource(code)
    expect(analysis.requiresRuntime).toBe(false)
    expect(analysis.matcher).toBe('/dashboard/:path*')
    expect(analysis.rules).toHaveLength(1)
  })

  it('decodes line continuations in matcher string literals', () => {
    const code =
      'export const config = {\n' +
      "  matcher: '/api/\\\nx',\n" +
      '}\n' +
      'export function proxy(request) {\n' +
      "  if (request.rariUrl.pathname === '/api/x')\n" +
      "    return RariResponse.redirect(new URL('/y', request.url), 308)\n" +
      '  return RariResponse.next()\n' +
      '}\n'
    const analysis = analyzeProxySource(code)
    expect(analysis.requiresRuntime).toBe(false)
    expect(analysis.matcher).toBe('/api/x')
  })

  it('decodes JavaScript string escapes in matcher literals', () => {
    const code = `
      export const config = {
        matcher: '/api/\\u0078',
      }

      export function proxy(request) {
        if (request.rariUrl.pathname === '/api/x')
          return RariResponse.redirect(new URL('/y', request.url), 308)
        return RariResponse.next()
      }
    `
    const analysis = analyzeProxySource(code)
    expect(analysis.requiresRuntime).toBe(false)
    expect(analysis.matcher).toBe('/api/x')
    expect(analysis.rules).toHaveLength(1)
  })

  it('forces runtime for invalid hex or unicode escapes in matcher literals', () => {
    const invalidHex = `
      export const config = {
        matcher: '/api/\\xZZ',
      }

      export function proxy(request) {
        return RariResponse.next()
      }
    `
    const invalidUnicode = `
      export const config = {
        matcher: '/api/\\uZZZZ',
      }

      export function proxy(request) {
        return RariResponse.next()
      }
    `
    for (const code of [invalidHex, invalidUnicode]) {
      const analysis = analyzeProxySource(code)
      expect(analysis.requiresRuntime).toBe(true)
      expect(analysis.matcher).toBeUndefined()
    }
  })

  it('forces runtime when string matcher is part of a composite expression', () => {
    const code = `
      export const config = {
        matcher: '/api' + '/x',
      }

      export function proxy(request) {
        return RariResponse.next()
      }
    `
    const analysis = analyzeProxySource(code)
    expect(analysis.requiresRuntime).toBe(true)
    expect(analysis.matcher).toBeUndefined()
  })

  it('forces runtime when array matcher continues after the closing bracket', () => {
    const code = `
      export const config = {
        matcher: ['/api'] . concat(['/x']),
      }

      export function proxy(request) {
        return RariResponse.next()
      }
    `
    const analysis = analyzeProxySource(code)
    expect(analysis.requiresRuntime).toBe(true)
    expect(analysis.matcher).toBeUndefined()
  })

  it('forces runtime for computed matcher keys', () => {
    const literalComputed = `
      export const config = {
        ['matcher']: '/dash',
      }

      export function proxy(request) {
        if (request.rariUrl.pathname === '/dash')
          return RariResponse.redirect(new URL('/y', request.url), 308)
        return RariResponse.next()
      }
    `
    const literalAnalysis = analyzeProxySource(literalComputed)
    expect(literalAnalysis.requiresRuntime).toBe(true)
    expect(literalAnalysis.matcher).toBeUndefined()
    expect(literalAnalysis.rules).toEqual([])

    const dynamicComputed = `
      const key = 'matcher'
      export const config = {
        [key]: '/dash',
      }

      export function proxy(request) {
        return RariResponse.next()
      }
    `
    const dynamicAnalysis = analyzeProxySource(dynamicComputed)
    expect(dynamicAnalysis.requiresRuntime).toBe(true)
    expect(dynamicAnalysis.matcher).toBeUndefined()
  })

  it('forces runtime for top-level config spreads that may omit matcher', () => {
    const code = `
      const extra = { matcher: '/from-spread' }
      export const config = { ...extra }

      export function proxy(request) {
        if (request.rariUrl.pathname === '/from-spread')
          return RariResponse.redirect(new URL('/y', request.url), 308)
        return RariResponse.next()
      }
    `
    const analysis = analyzeProxySource(code)
    expect(analysis.requiresRuntime).toBe(true)
    expect(analysis.matcher).toBeUndefined()
    expect(analysis.rules).toEqual([])
  })

  it('preserves nested spreads while still extracting top-level matcher', () => {
    const code = `
      export const config = {
        matcher: '/x',
        options: { ...{ a: 1 } },
      }

      export function proxy(request) {
        return RariResponse.next()
      }
    `
    const analysis = analyzeProxySource(code)
    expect(analysis.requiresRuntime).toBe(false)
    expect(analysis.matcher).toBe('/x')
  })

  it('forces runtime for quoted matcher keys with non-literal values', () => {
    const code = `
      const paths = '/dash'
      export const config = { 'matcher': paths }

      export function proxy(request) {
        if (request.rariUrl.pathname === '/dash')
          return RariResponse.redirect(new URL('/y', request.url), 308)
        return RariResponse.next()
      }
    `
    const analysis = analyzeProxySource(code)
    expect(analysis.requiresRuntime).toBe(true)
    expect(analysis.matcher).toBeUndefined()
    expect(analysis.rules).toEqual([])
  })

  it('extracts quoted matcher keys with static string values', () => {
    const code = `
      export const config = { "matcher": '/dash' }

      export function proxy(request) {
        if (request.rariUrl.pathname === '/dash')
          return RariResponse.redirect(new URL('/y', request.url), 308)
        return RariResponse.next()
      }
    `
    const analysis = analyzeProxySource(code)
    expect(analysis.requiresRuntime).toBe(false)
    expect(analysis.matcher).toBe('/dash')
    expect(analysis.rules).toHaveLength(1)
  })

  it('ignores nested options.matcher when extracting the config matcher', () => {
    const nestedOnly = `
      export const config = {
        options: {
          matcher: '/nested',
        },
      }

      export function proxy(request) {
        return RariResponse.next()
      }
    `
    const nestedOnlyAnalysis = analyzeProxySource(nestedOnly)
    expect(nestedOnlyAnalysis.requiresRuntime).toBe(false)
    expect(nestedOnlyAnalysis.matcher).toBeUndefined()

    const nestedBeforeTopLevel = `
      export const config = {
        options: {
          matcher: '/nested',
        },
        matcher: '/top',
      }

      export function proxy(request) {
        if (request.rariUrl.pathname === '/top')
          return RariResponse.redirect(new URL('/y', request.url), 308)
        return RariResponse.next()
      }
    `
    const nestedBeforeTopLevelAnalysis = analyzeProxySource(nestedBeforeTopLevel)
    expect(nestedBeforeTopLevelAnalysis.requiresRuntime).toBe(false)
    expect(nestedBeforeTopLevelAnalysis.matcher).toBe('/top')
  })

  it('ignores braces inside strings when extracting config', () => {
    const code = `
      export const config = {
        note: "has } brace",
        matcher: '/dashboard/:path*',
      }

      export function proxy(request) {
        if (request.rariUrl.pathname === '/dashboard')
          return RariResponse.redirect(new URL('/app', request.url), 308)
        return RariResponse.next()
      }
    `
    const analysis = analyzeProxySource(code)
    expect(analysis.requiresRuntime).toBe(false)
    expect(analysis.matcher).toBe('/dashboard/:path*')
    expect(analysis.rules).toHaveLength(1)
  })

  it('resolves the module-level matcher binding instead of a nested declaration', () => {
    const code = `
      function setup() {
        const matcher = '/wrong'
        return matcher
      }

      const matcher = '/dashboard/:path*'
      export const config = { matcher }

      export function proxy(request) {
        if (request.rariUrl.pathname === '/dashboard')
          return RariResponse.redirect(new URL('/app', request.url), 308)
        return RariResponse.next()
      }
    `
    const analysis = analyzeProxySource(code)
    expect(analysis.requiresRuntime).toBe(false)
    expect(analysis.matcher).toBe('/dashboard/:path*')
    expect(analysis.rules).toHaveLength(1)
  })

  it('forces runtime when matcher binding resolution is uncertain', () => {
    const code = `
      let matcher = '/dashboard/:path*'
      export const config = { matcher }

      export function proxy(request) {
        if (request.rariUrl.pathname === '/dashboard')
          return RariResponse.redirect(new URL('/app', request.url), 308)
        return RariResponse.next()
      }
    `
    const analysis = analyzeProxySource(code)
    expect(analysis.requiresRuntime).toBe(true)
    expect(analysis.matcher).toBeUndefined()
    expect(analysis.rules).toEqual([])
  })

  it('sends a plain block under a matcher to the runtime', () => {
    const manifest = buildProxyManifest({
      proxyFile: 'src/proxy.ts',
      code: `
        export const config = { matcher: '/admin/:path*' }
        export function proxy() {
          return new Response('Forbidden', { status: 403 })
        }
      `,
      bundlePath: 'server/proxy_abc123.js',
      generated: '2026-01-01T00:00:00.000Z',
    })

    expect(manifest).toEqual({
      proxyFile: 'src/proxy.ts',
      enabled: true,
      generated: '2026-01-01T00:00:00.000Z',
      rules: [],
      requiresRuntime: true,
      bundlePath: 'server/proxy_abc123.js',
      matcher: '/admin/:path*',
    })
  })

  const redirect = `return RariResponse.redirect(new URL('/b', request.url), 308)`
  const onPath = `if (request.rariUrl.pathname === '/a') ${redirect}`
  const proxyWith = (body: string) => `
    export function proxy(request) {
      ${body}
      return RariResponse.next()
    }
  `

  it.each([
    [
      'a redirect followed by a block on another path',
      proxyWith(`${onPath}
        if (request.rariUrl.pathname === '/admin') return new Response('Forbidden', { status: 403 })`),
    ],
    [
      'a redirect nested inside another condition',
      proxyWith(`if (request.method === 'POST') { ${onPath} }`),
    ],
    [
      'a helper that may return a response',
      proxyWith(`${onPath}
        const blocked = guard(request)
        if (blocked) return blocked`),
    ],
    [
      'a returned helper call',
      `export function proxy(request) { ${onPath}\n return guard(request) }`,
    ],
    [
      'an unconditional Response.redirect',
      `export function proxy() { return Response.redirect('/b') }`,
    ],
    [
      'a pass that shields a later rule',
      proxyWith(`if (request.rariUrl.pathname === '/a') return\n ${onPath}`),
    ],
    ['a condition on another object', proxyWith(`if (other.pathname === '/a') ${redirect}`)],
    ['an undeclared pathname', proxyWith(`if (pathname === '/a') ${redirect}`)],
    [
      'a pathname rebuilt from the request',
      proxyWith(`const pathname = request.rariUrl.pathname.toLowerCase()
        if (pathname === '/a') ${redirect}`),
    ],
    [
      'a sticky trailing slash strip',
      proxyWith(`const pathname = request.rariUrl.pathname.replace(/\\/$/y, '')
        if (pathname === '/a') ${redirect}`),
    ],
    [
      'a sticky global trailing slash strip',
      proxyWith(`const pathname = request.rariUrl.pathname.replace(/\\/+$/gy, '')
        if (pathname === '/a') ${redirect}`),
    ],
    [
      'a source a rule would widen',
      proxyWith(`if (request.rariUrl.pathname === '/a/') ${redirect}`),
    ],
    [
      'a protocol-relative destination',
      proxyWith(`if (request.rariUrl.pathname === '/a')
        return RariResponse.redirect(new URL('//other.test/b', request.url))`),
    ],
    [
      'a non-redirect status',
      proxyWith(`if (request.rariUrl.pathname === '/a')
        return RariResponse.redirect(new URL('/b', request.url), 403)`),
    ],
    ['a replaced RariResponse', `import { RariResponse } from './mine'\n${proxyWith(onPath)}`],
    ['top-level code', `guard.install()\n${proxyWith(onPath)}`],
    ['a wrapped proxy', `export const proxy = withAuth(() => RariResponse.next())`],
    ['a re-exported proxy', `export { proxy } from './auth'`],
    ['a request named URL', `export function proxy(URL) { ${onPath} }`],
    ['a request named RariResponse', `export const proxy = (RariResponse) => { ${onPath} }`],
    ['an event named URL', `export function proxy(request, URL) { ${onPath} }`],
    ['an event named RariResponse', `export function proxy(request, RariResponse) { ${onPath} }`],
    ['a function expression named URL', `export const proxy = function URL(request) { ${onPath} }`],
    ['a default export named URL', `export default function URL(request) { ${onPath} }`],
    ['a syntax error', 'export function proxy( {'],
    [
      'a redirect to a slash spelling of its own source',
      proxyWith(`if (request.rariUrl.pathname === '/a')
        return RariResponse.redirect(new URL('/a/', request.url))`),
    ],
    [
      'a redirect that parses to a slash spelling of another source',
      proxyWith(`${onPath}
        if (request.rariUrl.pathname === '/c')
          return RariResponse.redirect(new URL('https://example.test/x/../a/', request.url))`),
    ],
    [
      'a rewrite with dot segments',
      proxyWith(`if (request.rariUrl.pathname === '/a')
        return RariResponse.rewrite(new URL('/v1/../docs', request.url))`),
    ],
    [
      'a rewrite with characters URL parsing encodes',
      proxyWith(`if (request.rariUrl.pathname === '/a')
        return RariResponse.rewrite(new URL('/{docs}', request.url))`),
    ],
    [
      'a destination that is not a URL',
      proxyWith(`if (request.rariUrl.pathname === '/a')
        return RariResponse.redirect(new URL('https://[', request.url))`),
    ],
    ['a binding that reads itself', `export const value = value\n${proxyWith(onPath)}`],
    ['a read of a later binding', `const first = second\nconst second = 1\n${proxyWith(onPath)}`],
    ['a read of an unknown name', `export const value = missing\n${proxyWith(onPath)}`],
    ['an object holding an unbound name', `const value = { value }\n${proxyWith(onPath)}`],
    [
      'a spread that invokes a getter',
      `const value = { ...{ get key() { throw new Error() } } }\n${proxyWith(onPath)}`,
    ],
    [
      'a nested spread that invokes a getter',
      `const value = { ...{ ...{ get key() { throw new Error() } } } }\n${proxyWith(onPath)}`,
    ],
    [
      'a read of a type-only import',
      `import type { RariRequest } from 'rari'\nconst value = RariRequest\n${proxyWith(onPath)}`,
    ],
  ])('requires runtime for %s', (_, code) => {
    const analysis = analyzeProxySource(code)
    expect(analysis.requiresRuntime).toBe(true)
    expect(analysis.rules).toEqual([])
  })

  it.each([
    ['a typed config', `export const config: ProxyConfig = { matcher: '/admin/:path*' }`],
    ['a specifier export', `const config = { matcher: '/admin/:path*' }\nexport { config }`],
    ['a renamed export', `const other = { matcher: '/admin/:path*' }\nexport { other as config }`],
    ['a star re-export', `export * from './proxy-config'`],
    ['a computed config', `export const config = makeConfig()`],
    [
      'a commented-out config before a typed one',
      `// export const config = { matcher: '/old' }\nexport const config: ProxyConfig = { matcher: '/admin' }`,
    ],
    ['a prototype matcher', `export const config = { __proto__: { matcher: '/admin' } }`],
    ['a repeated matcher', `export const config = { matcher: '/a', matcher: '/admin' }`],
  ])('never applies rules outside the matcher of %s', (_, configCode) => {
    const analysis = analyzeProxySource(`${configCode}\n${proxyWith(onPath)}`)
    expect(analysis.requiresRuntime).toBe(true)
    expect(analysis.rules).toEqual([])
    expect(analysis.matcher).toBeUndefined()
  })

  it.each([
    [
      'an array push',
      `export const config = { matcher: [/* base */ '/a'] }\nconfig.matcher.push('/b')`,
    ],
    ['a reassignment', `export const config = { matcher: '/a' }\nconfig.matcher = '/b'`],
    [
      'a push on the shorthand binding',
      `const matcher = ['/a']\nexport const config = { matcher }\nmatcher.push('/b')`,
    ],
    ['a call given the config', `export const config = { matcher: ['/a'] }\nextend(config)`],
    [
      'a second declarator',
      `export const config = { matcher: ['/a'] }, added = config.matcher.push('/b')`,
    ],
  ])('omits a matcher that module code can change with %s', (_, configCode) => {
    const analysis = analyzeProxySource(`${configCode}\n${proxyWith(onPath)}`)
    expect(analysis.requiresRuntime).toBe(true)
    expect(analysis.rules).toEqual([])
    expect(analysis.matcher).toBeUndefined()
  })

  it.each([
    ['an object pattern', `export const { version } = metadata`],
    ['an array pattern', `export const [first, second = 1] = values`],
    ['a renaming pattern', `export const { config: version, ...others } = metadata`],
    ['a type-only star', `export type * from './types'`],
  ])('keeps the matcher beside an exported %s that does not bind config', (_, statement) => {
    const analysis = analyzeProxySource(`
      export const config = { matcher: '/admin' }
      ${statement}
      ${proxyWith(onPath)}
    `)
    expect(analysis.requiresRuntime).toBe(true)
    expect(analysis.matcher).toBe('/admin')
  })

  it.each([
    [
      'an exported var declared again',
      `export var proxy = () => null
       var proxy = () => new Response(null, { status: 403 })`,
    ],
    [
      'an exported var declared twice in one statement',
      `export var proxy = () => null, proxy = () => new Response(null, { status: 403 })`,
    ],
    [
      'an exported function declared again as a var',
      `export function proxy() {}
       var proxy = () => new Response(null, { status: 403 })`,
    ],
  ])('requires runtime for %s', (_, code) => {
    const analysis = analyzeProxySource(code, 'proxy.js')
    expect(analysis.requiresRuntime).toBe(true)
    expect(analysis.rules).toEqual([])
  })

  const rewriteOnPath = `export function proxy(request) {
    if (request.rariUrl.pathname === '/a') return RariResponse.rewrite(new URL('/b', request.url))
  }`

  it.each([
    ['a comment in its array', `export const config = { matcher: [/* paths */ '/a'] }`],
    ['a comment before its value', `export const config = { matcher: /* paths */ '/a' }`],
    ['a bracket in an array pattern', `export const config = { matcher: ['/a/[id]'] }`],
    ['a brace in an array pattern', `export const config = { matcher: ['/a{/b}?'] }`],
    ['a quote inside a pattern', `export const config = { matcher: "/it's" }`],
    ['an empty pattern', `export const config = { matcher: ['', '/a'] }`],
    [
      'a comment in its shorthand binding',
      `const matcher = [/* paths */ '/a']\nexport const config = { matcher }`,
    ],
    [
      'its shorthand binding declared second',
      `const version = 1, matcher = '/a'\nexport const config = { matcher }`,
    ],
  ])('keeps running a proxy whose matcher has %s', (_, configCode) => {
    const analysis = analyzeProxySource(`${configCode}\n${rewriteOnPath}`)
    expect(analysis.requiresRuntime).toBe(true)
    expect(analysis.rules).toEqual([])
    expect(analysis.matcher).toBeDefined()
  })

  it.each([
    ['a string', `export const config = { matcher: '/a/[id]' }`],
    ['a quoted key', `export const config = { 'matcher': "/a" }`],
    ['a multiline array', `export const config = {\n matcher: [\n '/a',\n \`/c\`,\n ],\n }`],
    ['a shorthand binding', `const matcher = ['/a']\nexport const config = { matcher }`],
    [
      'a first declarator',
      `export const matcher = '/a', version = 1\nexport const config = { matcher }`,
    ],
  ])('keeps static rules beside a matcher written as %s', (_, configCode) => {
    const analysis = analyzeProxySource(`${configCode}\n${rewriteOnPath}`)
    expect(analysis.requiresRuntime).toBe(false)
    expect(analysis.rules).toHaveLength(1)
  })

  it('keeps the matcher of a config declared beside other bindings', () => {
    const manifest = buildProxyManifest({
      proxyFile: 'src/proxy.ts',
      code: `
        export const config = { matcher: '/admin' }, version = 1
        export function proxy(request) {
          if (!request.headers.get('authorization'))
            return new Response('Forbidden', { status: 403 })
        }
      `,
    })

    expect(manifest.requiresRuntime).toBe(true)
    expect(manifest.matcher).toBe('/admin')
  })

  it.each([
    ['satisfies', `export const config = { matcher: '/a' } satisfies ProxyConfig`],
    ['as const', `export const config = { matcher: '/a' } as const`],
  ])('reads the matcher of a config with %s', (_, configCode) => {
    const analysis = analyzeProxySource(`${configCode}\n${proxyWith(onPath)}`)
    expect(analysis.requiresRuntime).toBe(false)
    expect(analysis.matcher).toBe('/a')
  })

  it.each([
    ['an arrow function', `export const proxy = (request) => { ${onPath} }`],
    ['a default export', `export default function proxy(request) { ${onPath} }`],
    [
      'imports from rari and types',
      `import type { RariRequest } from 'rari'
       import { RariResponse } from 'rari'
       export async function proxy(request: RariRequest) { ${onPath}\n return RariResponse.next() }`,
    ],
    [
      'a global trailing slash strip',
      `export function proxy(request) {
         const normalizedPath = request.rariUrl.pathname.replace(/\\/+$/g, '')
         if (normalizedPath === '/a') ${redirect}
       }`,
    ],
    [
      'reads of names already bound',
      `import { RariResponse } from 'rari'
       const first = 1
       const second = [first, undefined, RariResponse, helper]
       function helper() {}
       ${proxyWith(onPath)}`,
    ],
  ])('keeps static rules for %s', (_, code) => {
    const analysis = analyzeProxySource(code)
    expect(analysis.requiresRuntime).toBe(false)
    expect(analysis.rules).toEqual([
      { source: '/a', type: 'redirect', destination: '/b', permanent: true },
    ])
  })

  // The server also matches a rule against other slash spellings of its source.
  it.each([
    [
      'a request parameter of another name',
      `export function proxy(req) {
         if (req.rariUrl.pathname === '/a') return RariResponse.rewrite(new URL('/b', req.url))
       }`,
    ],
    [
      'a pathname held under another name',
      proxyWith(`const path = request.rariUrl.pathname\n if (path === '/a') ${redirect}`),
    ],
    [
      'parenthesized comparisons',
      proxyWith(`if ((request.rariUrl.pathname === '/a')) ${redirect}`),
    ],
    [
      'comparisons of two pathname names',
      proxyWith(`const { pathname } = request.rariUrl
        if (pathname === '/a' || request.rariUrl.pathname === '/c') ${redirect}`),
    ],
    [
      'a trailing comma in the redirect',
      proxyWith(`if (request.rariUrl.pathname === '/a')
        return RariResponse.redirect(new URL('/b', request.url), 308,)`),
    ],
    ['a runtime marker in a comment', proxyWith(`// no await needed\n ${onPath}`)],
    [
      'an inline trailing slash strip',
      proxyWith(`if (request.rariUrl.pathname.replace(/\\/$/, '') === '/a') ${redirect}`),
    ],
  ])('keeps running a proxy with %s', (_, code) => {
    const analysis = analyzeProxySource(code)
    expect(analysis.requiresRuntime).toBe(true)
    expect(analysis.rules).toEqual([])
  })

  it.each([
    ['a parameter', `function helper(config) { return config }`],
    ['a destructured parameter', `const helper = ({ options: [config] = [] }) => config`],
    ['a rest parameter', `function helper(...config) { return config }`],
    ['a local constant', `function helper() { const config = {}\n return config }`],
    ['a hoisted variable', `function helper() { config = 1\n if (true) { var config } }`],
    ['a block binding', `{ const config = {}\n config.matcher = '/b' }`],
    ['a catch parameter', `function helper() { try {} catch (config) { return config } }`],
    ['a loop binding', `function helper(list) { for (const config of list) config.use() }`],
    ['a function expression name', `const helper = function config() { return config }`],
    [
      'a classic loop counter',
      `function helper(list) { for (let config = 0; config < list.length; config++) list[config]() }`,
    ],
    ['a property of another object', `const other = { config: 1 }\nconst value = other.config`],
    ['a type member', `interface Options { config?: string }`],
    ['a parameter of a declared function', `declare function read(config: string): void`],
    ['a parameter of a function type', `type Read = (config: string) => void`],
  ])('keeps the matcher beside %s of the same name', (_, helper) => {
    const analysis = analyzeProxySource(`
      export const config = { matcher: '/admin' }
      ${helper}
      export function proxy(request) {
        if (!request.headers.get('authorization')) return new Response(null, { status: 403 })
      }
    `)
    expect(analysis.requiresRuntime).toBe(true)
    expect(analysis.matcher).toBe('/admin')
  })

  it.each([
    ['inside a function', `function widen() { config.matcher = '/b' }`],
    ['beside a shadowing parameter', `function helper(config) {}\nconfig.matcher = '/b'`],
    ['after a shadowing block', `{ const config = 1 }\nextend(config)`],
    ['in a parameter default', `function widen(value = config) { const config = 1 }`],
    ['as a computed key', `const value = other[config]`],
    ['as a shorthand property', `extend({ config })`],
  ])('omits a matcher whose config is referenced %s', (_, reference) => {
    const analysis = analyzeProxySource(
      `export const config = { matcher: '/a' }\n${reference}\n${proxyWith(onPath)}`,
    )
    expect(analysis.requiresRuntime).toBe(true)
    expect(analysis.matcher).toBeUndefined()
  })

  it('buildProxyManifest omits bundlePath for static proxies', () => {
    const manifest = buildProxyManifest({
      proxyFile: 'src/proxy.ts',
      code: `
        export function proxy(request) {
          if (request.rariUrl.pathname === '/a')
            return RariResponse.redirect(new URL('/b', request.url), 308)
          return RariResponse.next()
        }
      `,
      bundlePath: 'server/proxy_abc123.js',
      generated: '2026-01-01T00:00:00.000Z',
    })

    expect(manifest).toEqual({
      proxyFile: 'src/proxy.ts',
      enabled: true,
      generated: '2026-01-01T00:00:00.000Z',
      rules: [
        {
          source: '/a',
          type: 'redirect',
          destination: '/b',
          permanent: true,
        },
      ],
      requiresRuntime: false,
    })
  })

  it('buildProxyManifest includes bundlePath when runtime is required', () => {
    const manifest = buildProxyManifest({
      proxyFile: 'src/proxy.ts',
      code: `
        export function proxy(request) {
          if (!request.cookies.get('auth'))
            return RariResponse.redirect(new URL('/login', request.url))
          return RariResponse.next()
        }
      `,
      bundlePath: 'server/proxy_abc123.js',
      generated: '2026-01-01T00:00:00.000Z',
    })

    expect(manifest.requiresRuntime).toBe(true)
    expect(manifest.bundlePath).toBe('server/proxy_abc123.js')
  })
})
