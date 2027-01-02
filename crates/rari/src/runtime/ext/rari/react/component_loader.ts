/// <reference path="../core/types.d.ts" />

interface ComponentRegistrationResult {
  success: boolean
  error?: string
  hasDefault?: boolean
  exportCount?: number
  exports?: string[]
}

interface ModuleNamespace {
  default?: unknown
  [key: string]: unknown
}

function isDebugComponentLogging(): boolean {
  try {
    const rustLog = g.Deno.env.get('RUST_LOG')
    return rustLog === 'debug' || rustLog === 'trace'
  } catch {
    return false
  }
}

function bindComponentGlobal(
  componentId: string,
  value: unknown,
): ComponentRegistrationResult | null {
  if (componentId in g) {
    return {
      success: false,
      error: `Component ${componentId} would overwrite existing global`,
    }
  }
  ;(g as Record<string, unknown>)[componentId] = value
  return null
}

/** The export that supplies the component: the default, else the first function. */
function componentExport(
  moduleNamespace: Readonly<ModuleNamespace>,
  isApiRoute: boolean,
  isServerAction: boolean,
): string | undefined {
  if (typeof moduleNamespace.default === 'function') return 'default'
  if (isApiRoute || isServerAction) return undefined
  return Object.keys(moduleNamespace).find(key => typeof moduleNamespace[key] === 'function')
}

/** The exports a render can use: functions, and objects such as `memo` components or `metadata`. */
function usableExports(moduleNamespace: Readonly<ModuleNamespace>): string[] {
  return Object.entries(moduleNamespace).flatMap(([name, value]) => {
    if (typeof value === 'function') return [name]
    return typeof value === 'object' && value != null ? [`${name} (object)`] : []
  })
}

function warnExportCollision(
  key: string,
  componentId: string,
  exportOwners: Readonly<Record<string, string>>,
): void {
  const existingOwner = Object.hasOwn(exportOwners, key) ? exportOwners[key] : null
  if (existingOwner != null && existingOwner !== '') {
    console.warn(
      `Export name collision detected: "${key}" from component "${componentId}" ` +
        `already came from component "${existingOwner}". Keeping the first-registered value.`,
    )
    return
  }
  console.warn(
    `Export name collision detected: "${key}" from component "${componentId}" ` +
      `collides with existing g property. Export will not be registered.`,
  )
}

function registerNamedExports(
  moduleNamespace: Readonly<ModuleNamespace>,
  componentId: string,
  // oxlint-disable-next-line typescript/prefer-readonly-parameter-types
  exportOwners: Record<string, string>,
): void {
  const debug = isDebugComponentLogging()
  for (const [key, value] of Object.entries(moduleNamespace)) {
    if (key === 'default' || typeof value !== 'function') continue
    if (!(key in g)) {
      ;(g as Record<string, unknown>)[key] = value
      exportOwners[key] = componentId
      continue
    }
    if (debug) warnExportCollision(key, componentId, exportOwners)
  }
}

async function registerComponent(
  moduleSpecifier: string,
  componentId: string,
  skipGlobalBinding = false,
): Promise<ComponentRegistrationResult> {
  try {
    // oxlint-disable-next-line typescript/no-unsafe-assignment
    const moduleNamespace: ModuleNamespace = await import(moduleSpecifier)

    const isApiRoute = componentId.includes('/route') || componentId.startsWith('api/')
    const isServerAction = componentId.startsWith('actions/')

    const exports = usableExports(moduleNamespace)

    if (!skipGlobalBinding) {
      const supplier = componentExport(moduleNamespace, isApiRoute, isServerAction)
      if (supplier != null) {
        const bindError = bindComponentGlobal(componentId, moduleNamespace[supplier])
        if (bindError != null) return bindError
        exports.push(`${supplier} as component`)
      } else if (!isApiRoute && !isServerAction) {
        return {
          success: false,
          error: `No default export or function exports found in component ${componentId}`,
        }
      }
    }

    const rari = (g['~rari'] ??= {})
    rari.exportOwners ??= {}
    const exportOwners = rari.exportOwners

    if (!skipGlobalBinding && !isApiRoute && !isServerAction) {
      registerNamedExports(moduleNamespace, componentId, exportOwners)
    }

    const rsc = (g['~rsc'] ??= {})
    rsc.modules ??= {}
    rsc.modules[componentId] = moduleNamespace

    return {
      success: true,
      hasDefault: moduleNamespace.default != null,
      exportCount: Object.keys(moduleNamespace).length,
      exports,
    }
  } catch (error) {
    console.error(`Failed to register component ${componentId}:`, error)
    return {
      success: false,
      error: error instanceof Error ? error.message : String(error),
    }
  }
}

;(g['~rari'] ??= {}).componentLoader = {
  registerComponent,
  usableExports,
}
