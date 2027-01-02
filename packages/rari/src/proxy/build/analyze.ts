// oxlint-disable typescript/prefer-readonly-parameter-types -- parser AST nodes
import type { ESTree } from 'vite-plus'
import type { ProxyManifest, ProxyRule } from '@/proxy/http/types'
import { parseSync, Visitor } from 'vite-plus'

// A proxy is skipped at runtime only when this file understands every node of its module.
// Rules also match other slash spellings of a source, so a proxy that the patterns below
// keep at runtime stays there, however its nodes read.

const RUNTIME_MARKER_REGEX =
  /\.cookies\b|\.headers\b|\.searchParams\b|\.geo\b|\.ip\b|\bwaitUntil\b|\bfetch\s*\(|RariResponse\.json\b|\.startsWith\s*\(|\.includes\s*\(|\.endsWith\s*\(|\bawait\b|`[^`]*\$\{/
const REDIRECT_OR_REWRITE_CALL_REGEX = /RariResponse\.(?:redirect|rewrite)\s*\(/
const IF_ACTION_REGEX =
  /if\s*\(([^)]+)\)(?:\s*\{)?\s+return\s+RariResponse\.(?:redirect|rewrite)\(\s*new\s+URL\(\s*(['"`])[^'"`]+\2\s*,[^)]+\)(?:\s*,\s*\d+)?\s*\)/g
const PATH_EQUALITY_CLAUSE_REGEX =
  /^(?:(request\.rariUrl\.pathname|pathname|normalizedPath)\s*===?\s*(['"`])[^'"`]+\2|(['"`])[^'"`]+\3\s*===?\s*(request\.rariUrl\.pathname|pathname|normalizedPath))$/

type Matcher = string | string[]

type FunctionNode = ESTree.Function | ESTree.ArrowFunctionExpression

type MatcherRead =
  | { readonly readable: true; readonly matcher?: Matcher; readonly runtimeOnly?: boolean }
  | { readonly readable: false }

/** Names the generated rules rely on, which the module must not redefine. */
const RESERVED_NAMES = new Set(['RariResponse', 'URL', 'undefined'])

const REDIRECT_STATUSES = new Set([301, 302, 303, 307, 308])

const TRAILING_SLASH_PATTERNS = new Set(['\\/$', '\\/+$'])
// Others, such as sticky, can leave the trailing slash in place.
const TRAILING_SLASH_FLAGS = new Set(['', 'g'])

// Matchers written in any other way have always run their proxy at runtime, and it stays there.
const PLAIN_STRING = /'[^'"`]+'|"[^'"`]+"|`[^'"`]+`/.source
const PLAIN_ITEM = /'[^'"`\]{]+'|"[^'"`\]{]+"|`[^'"`\]{]+`/.source
const PLAIN_ARRAY = String.raw`\[\s*(?:${PLAIN_ITEM})(?:\s*,\s*(?:${PLAIN_ITEM}))*(?:\s*,)?\s*\]`
const PLAIN_VALUE = `(?:${PLAIN_STRING}|${PLAIN_ARRAY})`
const PLAIN_PROPERTY_REGEX = new RegExp(`^(['"]?)matcher\\1\\s*:\\s*${PLAIN_VALUE}$`)
// A shorthand binding is plain only as the first of a `const` declaration.
const PLAIN_BINDING_REGEX = new RegExp(`(?<![^\\s;{}])const matcher\\s*=\\s*${PLAIN_VALUE}$`)

// A rule matches its source with slashes collapsed and trimmed, so only this form is exact.
const CANONICAL_SOURCE_REGEX = /^(?:\/|(?:\/[^/]+)+)$/

// Destinations the server can put into a `Location` or a URI as written: an http(s) URL
// or a rooted path, in printable ASCII without spaces or backslashes.
const DESTINATION_PREFIX_REGEX = /^(?:https?:\/\/|\/(?!\/))/
const UNSAFE_DESTINATION_CHAR_REGEX = /[^\x21-\x7E]|\\/
// Stands in for the request's origin, which the build does not know.
const PARSE_BASE = 'http://rari.invalid'
const REPEATED_SLASH_REGEX = /\/{2,}/g

export interface ProxyAnalysis {
  readonly requiresRuntime: boolean
  readonly rules: readonly ProxyRule[]
  readonly matcher?: ProxyManifest['matcher']
}

function unwrapType(node: ESTree.Expression): ESTree.Expression {
  return node.type === 'TSAsExpression' || node.type === 'TSSatisfiesExpression'
    ? unwrapType(node.expression)
    : node
}

function unwrapParentheses(node: ESTree.Expression): ESTree.Expression {
  return node.type === 'ParenthesizedExpression' ? unwrapParentheses(node.expression) : node
}

function readString(node: ESTree.Node): string | null {
  if (node.type === 'Literal') return typeof node.value === 'string' ? node.value : null
  if (node.type === 'TemplateLiteral' && node.expressions.length === 0)
    return node.quasis[0]?.value.cooked ?? null
  return null
}

function dottedName(node: ESTree.Node): string | null {
  if (node.type === 'Identifier') return node.name
  if (node.type !== 'MemberExpression' || node.computed || node.optional) return null
  const object = dottedName(node.object)
  return object == null || node.property.type !== 'Identifier'
    ? null
    : `${object}.${node.property.name}`
}

/**
 * Whether evaluating the expression on module load can do nothing but make a value.
 * Reading a name that is not in `bound` may throw.
 */
function isInert(node: ESTree.Expression, bound: ReadonlySet<string>): boolean {
  const value = unwrapType(node)
  if (value.type === 'ObjectExpression')
    return value.properties.every(property => isInertProperty(property, bound))
  if (value.type === 'ArrayExpression') {
    return value.elements.every(
      element => element == null || (element.type !== 'SpreadElement' && isInert(element, bound)),
    )
  }
  if (value.type === 'TemplateLiteral') return value.expressions.length === 0
  if (value.type === 'UnaryExpression')
    return value.operator === '-' && value.argument.type === 'Literal'
  if (value.type === 'Identifier') return bound.has(value.name)
  return (
    value.type === 'Literal' ||
    value.type === 'ArrowFunctionExpression' ||
    value.type === 'FunctionExpression'
  )
}

function isInertProperty(property: ESTree.ObjectPropertyKind, bound: ReadonlySet<string>): boolean {
  if (property.type !== 'SpreadElement') return !property.computed && isInert(property.value, bound)
  // Copying a property runs its getter.
  return (
    property.argument.type === 'ObjectExpression' &&
    property.argument.properties.every(
      copied => copied.type === 'SpreadElement' || copied.kind === 'init',
    ) &&
    isInert(property.argument, bound)
  )
}

function propertyKey(property: ESTree.ObjectPropertyKind): string | null {
  if (property.type !== 'Property' || property.computed) return null
  if (property.key.type === 'Identifier') return property.key.name
  return property.key.type === 'Literal' ? String(property.key.value) : null
}

function bindsName(pattern: ESTree.Node, name: string): boolean {
  if (pattern.type === 'Identifier') return pattern.name === name
  if (pattern.type === 'AssignmentPattern') return bindsName(pattern.left, name)
  if (pattern.type === 'RestElement') return bindsName(pattern.argument, name)
  if (pattern.type === 'ArrayPattern')
    return pattern.elements.some(element => element != null && bindsName(element, name))
  if (pattern.type !== 'ObjectPattern') return false
  return pattern.properties.some(property =>
    bindsName(property.type === 'RestElement' ? property : property.value, name),
  )
}

function exportsName(statement: ESTree.Statement | ESTree.Directive, name: string): boolean {
  if (statement.type === 'ExportAllDeclaration')
    return statement.exported == null && statement.exportKind !== 'type'
  if (statement.type !== 'ExportNamedDeclaration' || statement.exportKind === 'type') return false

  const { declaration, specifiers } = statement
  if (declaration == null) {
    return specifiers.some(
      specifier =>
        specifier.exportKind !== 'type' &&
        (specifier.exported.type === 'Identifier'
          ? specifier.exported.name
          : specifier.exported.value) === name,
    )
  }
  if (declaration.type === 'VariableDeclaration') {
    return declaration.declarations.some(({ id }) => bindsName(id, name))
  }
  return (
    'id' in declaration && declaration.id?.type === 'Identifier' && declaration.id.name === name
  )
}

/** The declarator of a module-level `const name = ...` without a type annotation. */
function constDeclarator(
  statement: ESTree.Statement | ESTree.Directive,
  name: string,
): ESTree.VariableDeclarator | null {
  const declaration =
    statement.type === 'ExportNamedDeclaration' ? statement.declaration : statement
  if (declaration?.type !== 'VariableDeclaration' || declaration.kind !== 'const') return null

  const declarator = declaration.declarations.find(
    ({ id }) => id.type === 'Identifier' && id.name === name && id.typeAnnotation == null,
  )
  return declarator?.init == null ? null : declarator
}

function readMatcherValue(node: ESTree.Expression): Matcher | null {
  if (node.type !== 'ArrayExpression') {
    const pattern = readString(node)
    return pattern === '' ? null : pattern
  }

  const patterns: string[] = []
  for (const element of node.elements) {
    if (element == null) continue
    const pattern = readString(element)
    if (pattern == null) return null
    if (pattern !== '') patterns.push(pattern)
  }
  return patterns.length > 0 ? patterns : null
}

/**
 * The config's `matcher` property, `undefined` when it has none, or `null` when a matcher
 * could come from somewhere this cannot see.
 */
function findMatcherProperty(
  config: ESTree.ObjectExpression,
): ESTree.ObjectProperty | null | undefined {
  let matcher: ESTree.ObjectProperty | undefined
  for (const property of config.properties) {
    const key = propertyKey(property)
    // A spread, computed key or prototype can all supply a matcher that is not written here.
    if (key == null || key === '__proto__' || property.type !== 'Property') return null
    if (key !== 'matcher') continue
    if (matcher != null || property.kind !== 'init' || property.method) return null
    matcher = property
  }
  return matcher
}

/** Whether a statement of the block declares its own `name`. */
function declaresName(block: ESTree.BlockStatement, name: string): boolean {
  return block.body.some(statement => {
    if (statement.type === 'VariableDeclaration') {
      return (
        statement.kind !== 'var' && statement.declarations.some(({ id }) => bindsName(id, name))
      )
    }
    return (
      (statement.type === 'FunctionDeclaration' || statement.type === 'ClassDeclaration') &&
      statement.id?.name === name
    )
  })
}

/**
 * Whether the module refers to its binding of `name` in more places than the `expected`
 * ones that define it. Properties, types and locals of the same name are not references.
 */
function isReferencedElsewhere(program: ESTree.Program, name: string, expected: number): boolean {
  const places = new Set<number>()
  const propertyNames = new Set<number>()
  // Ranges in which `name` means something else.
  const excluded: ESTree.Span[] = []
  const functionBodies: ESTree.Span[] = []

  const exclude = (node: ESTree.Span) => {
    excluded.push(node)
  }
  const enterFunction = (node: ESTree.Function | ESTree.ArrowFunctionExpression) => {
    const ownName = node.type === 'FunctionExpression' && node.id?.name === name
    if (ownName || node.params.some(param => bindsName(param, name))) exclude(node)
    if (node.body != null) functionBodies.push(node.body)
  }
  const exitFunction = () => {
    functionBodies.pop()
  }
  const enterLoop = (head: ESTree.Node | null, loop: ESTree.Span) => {
    if (head?.type !== 'VariableDeclaration' || head.kind === 'var') return
    if (head.declarations.some(({ id }) => bindsName(id, name))) exclude(loop)
  }
  const skipKey = (node: { computed: boolean; key: ESTree.Span }) => {
    if (!node.computed) propertyNames.add(node.key.start)
  }

  new Visitor({
    'Identifier': node => {
      if (node.name === name) places.add(node.start)
    },
    'MemberExpression': node => {
      if (!node.computed) propertyNames.add(node.property.start)
    },
    'Property': node => {
      // A shorthand key is also the reference.
      if (!node.shorthand) skipKey(node)
    },
    'PropertyDefinition': skipKey,
    'MethodDefinition': skipKey,
    'FunctionDeclaration': enterFunction,
    'FunctionExpression': enterFunction,
    'ArrowFunctionExpression': enterFunction,
    'FunctionDeclaration:exit': exitFunction,
    'FunctionExpression:exit': exitFunction,
    'ArrowFunctionExpression:exit': exitFunction,
    'BlockStatement': node => {
      if (declaresName(node, name)) exclude(node)
    },
    'VariableDeclaration': node => {
      // `var` is local to the whole body of its function.
      const body = functionBodies.at(-1)
      if (node.kind !== 'var' || body == null) return
      if (node.declarations.some(({ id }) => bindsName(id, name))) exclude(body)
    },
    'CatchClause': node => {
      if (node.param != null && bindsName(node.param, name)) exclude(node)
    },
    'ForStatement': node => {
      enterLoop(node.init, node)
    },
    'ForInStatement': node => {
      enterLoop(node.left, node)
    },
    'ForOfStatement': node => {
      enterLoop(node.left, node)
    },
    'TSTypeAnnotation': exclude,
    'TSTypeAliasDeclaration': exclude,
    'TSInterfaceDeclaration': exclude,
    'TSDeclareFunction': exclude,
  }).visit(program)

  const references = [...places].filter(
    place =>
      !propertyNames.has(place) &&
      !excluded.some(range => place >= range.start && place < range.end),
  )
  return references.length > expected
}

function readConfigMatcher(program: ESTree.Program, code: string): MatcherRead {
  const exports = program.body.filter(statement => exportsName(statement, 'config'))
  if (exports.length === 0) return { readable: true }

  const [statement] = exports
  const declaration =
    statement.type === 'ExportNamedDeclaration' ? statement.declaration : undefined
  if (exports.length > 1 || declaration?.type !== 'VariableDeclaration') return { readable: false }
  const init = constDeclarator(statement, 'config')?.init
  const config = init == null ? null : unwrapType(init)
  if (config?.type !== 'ObjectExpression') return { readable: false }

  const property = findMatcherProperty(config)
  if (property === undefined) return { readable: true }
  if (property === null) return { readable: false }

  // Code that names the config can change its matcher.
  if (isReferencedElsewhere(program, 'config', 1)) return { readable: false }

  const binding = property.shorthand
    ? program.body.map(entry => constDeclarator(entry, 'matcher')).find(found => found != null)
    : undefined
  const value = property.shorthand ? binding?.init : property.value
  const matcher = value == null ? null : readMatcherValue(unwrapType(value))
  // An array bound to its own name can also be changed through that name.
  if (property.shorthand && Array.isArray(matcher) && isReferencedElsewhere(program, 'matcher', 2))
    return { readable: false }
  if (matcher == null) return { readable: false }

  const runtimeOnly =
    binding == null
      ? !PLAIN_PROPERTY_REGEX.test(code.slice(property.start, property.end))
      : !PLAIN_BINDING_REGEX.test(code.slice(0, binding.end))
  return { readable: true, matcher, runtimeOnly }
}

interface ProxyScope {
  readonly request: string
  /** Local names holding the pathname; `true` when its trailing slash is stripped. */
  readonly paths: Map<string, boolean>
}

/** Whether the expression is the pathname, and if so whether its trailing slash is stripped. */
function readPathname(node: ESTree.Expression, scope: ProxyScope): boolean | null {
  const name = dottedName(node)
  if (name != null) {
    if (name === `${scope.request}.rariUrl.pathname`) return false
    return scope.paths.get(name) ?? null
  }

  if (node.type !== 'CallExpression' || node.optional || node.arguments.length !== 2) return null
  const { callee } = node
  const [pattern, replacement] = node.arguments
  if (callee.type !== 'MemberExpression' || callee.computed || callee.optional) return null
  if (callee.property.type !== 'Identifier' || callee.property.name !== 'replace') return null
  if (pattern.type !== 'Literal' || !('regex' in pattern)) return null
  const { regex } = pattern
  if (!TRAILING_SLASH_PATTERNS.has(regex.pattern) || !TRAILING_SLASH_FLAGS.has(regex.flags))
    return null
  if (replacement.type === 'SpreadElement' || readString(replacement) !== '') return null
  return readPathname(callee.object, scope) == null ? null : true
}

function declarePathname(declarator: ESTree.VariableDeclarator, scope: ProxyScope): boolean {
  const { id, init } = declarator
  if (init == null) return false

  if (id.type === 'Identifier') {
    const stripped = readPathname(init, scope)
    if (stripped == null || RESERVED_NAMES.has(id.name)) return false
    scope.paths.set(id.name, stripped)
    return true
  }

  if (id.type !== 'ObjectPattern' || dottedName(init) !== `${scope.request}.rariUrl`) return false
  return id.properties.every(property => {
    if (property.type !== 'Property' || property.computed) return false
    const { key, value } = property
    if (key.type !== 'Identifier' || key.name !== 'pathname') return false
    if (value.type !== 'Identifier' || RESERVED_NAMES.has(value.name)) return false
    scope.paths.set(value.name, false)
    return true
  })
}

/** The paths a condition of `pathname === '...'` clauses joined by `||` is true for. */
function readSources(condition: ESTree.Expression, scope: ProxyScope): string[] | null {
  const node = unwrapParentheses(condition)
  if (node.type === 'LogicalExpression') {
    if (node.operator !== '||') return null
    const left = readSources(node.left, scope)
    const right = readSources(node.right, scope)
    return left == null || right == null ? null : [...left, ...right]
  }

  if (node.type !== 'BinaryExpression') return null
  if (node.operator !== '===' && node.operator !== '==') return null

  const leftString = readString(node.left)
  const source = leftString ?? readString(node.right)
  const stripped = readPathname(leftString == null ? node.left : node.right, scope)
  if (source == null || stripped == null || !CANONICAL_SOURCE_REGEX.test(source)) return null
  // A stripped root path is '', so comparing it to '/' never matches.
  return stripped && source === '/' ? null : [source]
}

type RuleAction = Pick<ProxyRule, 'type' | 'destination' | 'permanent'>

function readDestination(node: ESTree.Expression, scope: ProxyScope): string | null {
  if (node.type !== 'NewExpression' || dottedName(node.callee) !== 'URL') return null
  if (node.arguments.length !== 2) return null

  const [target, base] = node.arguments
  if (target.type === 'SpreadElement' || base.type === 'SpreadElement') return null
  const baseName = dottedName(base)
  if (!['url', 'rariUrl.href', 'rariUrl.origin'].some(n => baseName === `${scope.request}.${n}`))
    return null

  const destination = readString(target)
  if (destination == null || !DESTINATION_PREFIX_REGEX.test(destination)) return null
  if (UNSAFE_DESTINATION_CHAR_REGEX.test(destination)) return null
  return URL.canParse(destination, PARSE_BASE) ? destination : null
}

/** Whether URL parsing, which the proxy's destination goes through, leaves it as written. */
function isParsed(destination: string): boolean {
  const url = new URL(destination, PARSE_BASE)
  return (
    destination === (destination.startsWith('/') ? url.href.slice(url.origin.length) : url.href)
  )
}

function readAction(node: ESTree.Expression, scope: ProxyScope): RuleAction | null {
  if (node.type !== 'CallExpression' || node.optional) return null
  const count = node.arguments.length
  if (count < 1 || count > 2) return null

  const [url, status] = node.arguments
  if (url.type === 'SpreadElement') return null
  const destination = readDestination(url, scope)
  if (destination == null) return null

  const callee = dottedName(node.callee)
  // The server routes a rewrite rule's destination as written.
  if (callee === 'RariResponse.rewrite')
    return count === 1 && isParsed(destination) ? { type: 'rewrite', destination } : null
  if (callee !== 'RariResponse.redirect') return null

  if (count === 1) return { type: 'redirect', destination, permanent: false }
  if (status.type !== 'Literal' || typeof status.value !== 'number') return null
  if (!REDIRECT_STATUSES.has(status.value)) return null
  return {
    type: 'redirect',
    destination,
    permanent: status.value === 301 || status.value === 308,
  }
}

/** Whether returning this lets the request through unchanged. */
function isPass(node: ESTree.Expression | null): boolean {
  if (node == null) return true
  if (node.type === 'Literal') return node.value === null && !('regex' in node)
  if (node.type === 'Identifier') return node.name === 'undefined'
  return (
    node.type === 'CallExpression' &&
    node.arguments.length === 0 &&
    dottedName(node.callee) === 'RariResponse.next'
  )
}

function readBranch(statement: ESTree.IfStatement, scope: ProxyScope): ProxyRule[] | null {
  if (statement.alternate != null) return null

  let { consequent } = statement
  if (consequent.type === 'BlockStatement') {
    if (consequent.body.length !== 1) return null
    consequent = consequent.body[0]
  }
  if (consequent.type !== 'ReturnStatement' || consequent.argument == null) return null

  const sources = readSources(statement.test, scope)
  const action = readAction(consequent.argument, scope)
  if (sources == null || action == null) return null
  return sources.map(source => Object.assign({ source }, action))
}

/** The rules one statement of the proxy body amounts to; `null` if rules cannot express it. */
function readBodyStatement(
  statement: ESTree.Statement | ESTree.Directive,
  isLast: boolean,
  scope: ProxyScope,
): ProxyRule[] | null {
  // A pass before the end would have to shield its path from the rules after it.
  if (statement.type === 'ReturnStatement') return isLast && isPass(statement.argument) ? [] : null
  // Without a request parameter no condition or alias can refer to it.
  if (scope.request === '') return null
  if (statement.type === 'IfStatement') return readBranch(statement, scope)
  if (statement.type !== 'VariableDeclaration' || statement.kind !== 'const') return null
  return statement.declarations.every(declarator => declarePathname(declarator, scope)) ? [] : null
}

/** How the server reads a request path before it compares it with a rule source. */
function toRulePath(pathname: string): string {
  const collapsed = pathname.replace(REPEATED_SLASH_REGEX, '/')
  return collapsed.length > 1 && collapsed.endsWith('/') ? collapsed.slice(0, -1) : collapsed
}

/** Whether a redirect lands on another spelling of a source, which the rule matches again. */
function redirectsOntoRule(rules: readonly ProxyRule[]): boolean {
  const sources = new Set(rules.map(rule => rule.source))
  return rules.some(({ type, destination }) => {
    if (type !== 'redirect' || destination == null) return false
    const { pathname } = new URL(destination, PARSE_BASE)
    const matched = toRulePath(pathname)
    return matched !== pathname && sources.has(matched)
  })
}

/** The rules that do everything the proxy function does, or `null` if there are none. */
function readRules(proxy: FunctionNode): ProxyRule[] | null {
  if (proxy.generator || proxy.body == null) return null
  if (!proxy.params.every(param => param.type === 'Identifier')) return null
  // The function's own name and parameters would shadow the globals the rules rely on.
  const ownNames = [proxy.id?.name ?? '', ...proxy.params.map(param => param.name)]
  if (ownNames.some(name => RESERVED_NAMES.has(name))) return null
  if (proxy.body.type !== 'BlockStatement') return isPass(proxy.body) ? [] : null

  const scope: ProxyScope = {
    request: proxy.params.length > 0 ? proxy.params[0].name : '',
    paths: new Map(),
  }
  const rules: ProxyRule[] = []
  const { body } = proxy.body

  for (const [index, statement] of body.entries()) {
    const added = readBodyStatement(statement, index === body.length - 1, scope)
    if (added == null) return null
    rules.push(...added)
  }

  return redirectsOntoRule(rules) ? null : rules
}

function asFunction(node: ESTree.Node | null | undefined): FunctionNode | null {
  return node?.type === 'FunctionDeclaration' ||
    node?.type === 'FunctionExpression' ||
    node?.type === 'ArrowFunctionExpression'
    ? node
    : null
}

function isKnownImport(statement: ESTree.ImportDeclaration): boolean {
  if (statement.importKind === 'type') return true
  if (statement.source.value !== 'rari') return false
  return statement.specifiers.every(
    specifier =>
      !RESERVED_NAMES.has(specifier.local.name) ||
      (specifier.type === 'ImportSpecifier' &&
        specifier.imported.type === 'Identifier' &&
        specifier.imported.name === specifier.local.name),
  )
}

interface ModuleScope {
  readonly proxies: FunctionNode[]
  /** Names that can be read at this point of the module load. */
  readonly bound: Set<string>
}

/** Names the module can read before running any of its statements. */
function hoistedNames(statement: ESTree.Statement | ESTree.Directive): string[] {
  if (statement.type === 'ImportDeclaration') {
    if (statement.importKind === 'type') return []
    return statement.specifiers
      .filter(specifier => specifier.type !== 'ImportSpecifier' || specifier.importKind !== 'type')
      .map(specifier => specifier.local.name)
  }
  const declaration =
    statement.type === 'ExportNamedDeclaration' || statement.type === 'ExportDefaultDeclaration'
      ? statement.declaration
      : statement
  return declaration?.type === 'FunctionDeclaration' && declaration.id != null
    ? [declaration.id.name]
    : []
}

function readVariable(
  { id, init }: ESTree.VariableDeclarator,
  exported: boolean,
  scope: ModuleScope,
): boolean {
  if (id.type !== 'Identifier' || RESERVED_NAMES.has(id.name)) return false
  // A redeclared `var` replaces the function read before it.
  if (id.name === 'proxy' && scope.bound.has(id.name)) return false
  if (exported && id.name === 'proxy') {
    const proxy = asFunction(init)
    if (proxy == null) return false
    scope.proxies.push(proxy)
  } else if (init != null && !isInert(init, scope.bound)) {
    return false
  }

  scope.bound.add(id.name)
  return true
}

/** Collects the proxy functions a declaration exports; `false` if it may do anything else. */
function readDeclaration(
  declaration: ESTree.Statement | ESTree.Directive,
  exported: boolean,
  scope: ModuleScope,
): boolean {
  if (declaration.type === 'VariableDeclaration') {
    return declaration.declarations.every(declarator => readVariable(declarator, exported, scope))
  }
  if (declaration.type === 'FunctionDeclaration') {
    const name = declaration.id?.name ?? ''
    if (exported && name === 'proxy') scope.proxies.push(declaration)
    return !RESERVED_NAMES.has(name)
  }
  return (
    declaration.type === 'TSTypeAliasDeclaration' ||
    declaration.type === 'TSInterfaceDeclaration' ||
    declaration.type === 'TSDeclareFunction'
  )
}

function readStatement(
  statement: ESTree.Statement | ESTree.Directive,
  scope: ModuleScope,
): boolean {
  if (statement.type === 'EmptyStatement') return true
  if (statement.type === 'ExpressionStatement')
    return 'directive' in statement && statement.directive != null
  if (statement.type === 'ImportDeclaration') return isKnownImport(statement)
  if (statement.type === 'ExportDefaultDeclaration') {
    const proxy = asFunction(statement.declaration)
    if (proxy != null) scope.proxies.push(proxy)
    return proxy != null
  }
  if (statement.type !== 'ExportNamedDeclaration') return readDeclaration(statement, false, scope)
  if (statement.exportKind === 'type') return true
  return statement.declaration != null && readDeclaration(statement.declaration, true, scope)
}

/** Whether the condition compares one pathname name with string literals. */
function isKnownCondition(condition: string): boolean {
  if (condition.includes('&&')) return false
  const names = condition.split('||').map(clause => {
    const match = PATH_EQUALITY_CLAUSE_REGEX.exec(clause.trim())
    return match == null ? null : match[1] || match[4]
  })
  return names.every(name => name != null && name === names[0])
}

function keepsRuntime(code: string): boolean {
  if (RUNTIME_MARKER_REGEX.test(code)) return true
  if (!REDIRECT_OR_REWRITE_CALL_REGEX.test(code)) return false
  const conditions = Array.from(code.matchAll(IF_ACTION_REGEX), match => match[1])
  return conditions.length === 0 || !conditions.every(isKnownCondition)
}

/** The rules that do everything the module's proxy does, or `null` if there are none. */
function readStaticRules(program: ESTree.Program): ProxyRule[] | null {
  const scope: ModuleScope = {
    proxies: [],
    bound: new Set(['undefined', ...program.body.flatMap(hoistedNames)]),
  }
  if (!program.body.every(statement => readStatement(statement, scope))) return null
  const { proxies } = scope
  if (proxies.length > 1) return null
  return proxies.length === 0 ? [] : readRules(proxies[0])
}
// oxlint-enable typescript/prefer-readonly-parameter-types

export function analyzeProxySource(code: string, fileName: string = 'proxy.ts'): ProxyAnalysis {
  const { program, errors } = parseSync(fileName, code)
  if (errors.length > 0) return { requiresRuntime: true, rules: [] }

  const config = readConfigMatcher(program, code)
  const rules =
    config.readable && config.runtimeOnly !== true && !keepsRuntime(code)
      ? readStaticRules(program)
      : null

  return {
    requiresRuntime: rules == null,
    rules: rules ?? [],
    ...(config.readable && config.matcher != null ? { matcher: config.matcher } : {}),
  }
}

export function buildProxyManifest(options: {
  readonly proxyFile: string
  readonly code: string
  readonly bundlePath?: string
  readonly generated?: string
}): ProxyManifest {
  const analysis = analyzeProxySource(options.code, options.proxyFile)
  const requiresRuntime = analysis.requiresRuntime

  return {
    proxyFile: options.proxyFile,
    enabled: true,
    generated: options.generated ?? new Date().toISOString(),
    rules: analysis.rules,
    requiresRuntime,
    ...(requiresRuntime && options.bundlePath != null && options.bundlePath !== ''
      ? { bundlePath: options.bundlePath }
      : {}),
    ...(analysis.matcher != null ? { matcher: analysis.matcher } : {}),
  }
}
