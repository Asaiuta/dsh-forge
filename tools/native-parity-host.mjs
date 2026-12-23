#!/usr/bin/env node
/**
 * Small, isolated host for the installed DSH file/search tools plus a
 * schema-only PowerShell tool definition.
 *
 * Pass `modules` as the extracted `node_modules` directory, its
 * `@deepseek-ai` scope directory, or a directory containing `node_modules`.
 * The normal benchmark setup extracts only the installed DSH dependency
 * closure from app.asar. Five file/search tools are callable. `pwsh` is
 * captured against inert shell/jobs stubs for schema and guidance only; its
 * executor is never invoked. Glob/grep use DSH's packaged ripgrep runtime.
 */
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync } from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { pathToFileURL, fileURLToPath } from 'node:url'

const NATIVE_TOOLS = ['read', 'write', 'edit', 'glob', 'grep']
const DEFINITION_TOOLS = [...NATIVE_TOOLS, 'pwsh']
const PWSH_SCHEMA_CONFIG = Object.freeze({ enableRunInBackground: true, promoteOnTimeout: true })
const PWSH_SCHEMA_MODE = 'danger-full-access'
const MODULES_ENV = ['DSH_TOOLS_HOST_MODULES', 'DSH_FORGE_DSH_MODULES', 'DSH_FORGE_HOST_MODULES']

function packageEntry(modulesRoot, packageName) {
  return path.join(modulesRoot, ...packageName.split('/'), 'lib', 'index.js')
}

/** Find the node_modules root from either node_modules itself or its DSH scope directory. */
export function resolveHostModules(modules) {
  const requested = modules ?? MODULES_ENV.map(name => process.env[name]).find(Boolean)
  if (!requested) {
    throw new Error(`Pass { modules } or set ${MODULES_ENV.join(' / ')} to the extracted DSH node_modules directory.`)
  }

  const absolute = path.resolve(requested)
  const candidates = [
    absolute,
    path.join(absolute, 'node_modules'),
    path.dirname(absolute),
  ]
  for (const candidate of candidates) {
    if (existsSync(packageEntry(candidate, '@deepseek-ai/dsh-tool-fs'))
      && existsSync(packageEntry(candidate, '@deepseek-ai/dsh-tool-fs-search'))
      && existsSync(packageEntry(candidate, '@deepseek-ai/dsh-tool-pwsh'))
      && existsSync(packageEntry(candidate, '@deepseek-ai/dsh-fs-sandbox'))) {
      return candidate
    }
  }

  throw new Error(
    `Could not find the installed dsh-tool-fs, dsh-tool-fs-search, dsh-tool-pwsh, and dsh-fs-sandbox packages under ${absolute}. ` +
    'Expected <modules>/@deepseek-ai/<package>/lib/index.js or an @deepseek-ai directory.',
  )
}

function importPackage(modulesRoot, packageName) {
  return import(pathToFileURL(packageEntry(modulesRoot, packageName)).href)
}

function readPackageVersion(modulesRoot, packageName) {
  const filename = path.join(modulesRoot, ...packageName.split('/'), 'package.json')
  return JSON.parse(readFileSync(filename, 'utf8')).version
}

function renderText(rendered) {
  if (!Array.isArray(rendered)) return rendered == null ? '' : String(rendered)
  return rendered.map(part => typeof part?.text === 'string' ? part.text : '').filter(Boolean).join('\n')
}

function makePromptService() {
  const sections = []
  return {
    sections,
    tools() { return () => {} },
    section(section) {
      sections.push(section)
      return () => {
        const index = sections.indexOf(section)
        if (index !== -1) sections.splice(index, 1)
      }
    },
    getSectionOrder(name) {
      const order = { TOOL_READ: 100, TOOL_WRITE: 110, TOOL_EDIT: 120, TOOL_GLOB: 130, TOOL_GREP: 140, TOOL_PWSH: 1010 }
      return order[name] ?? 1000
    },
  }
}

/**
 * Mount the installed DSH native `read`, `write`, `edit`, `glob`, and `grep`
 * definitions against the DSH sandbox-capable local filesystem and subprocess services.
 * Capture `pwsh` metadata through the installed plugin with inert shell and
 * job stubs; only the five file/search definitions are callable.
 *
 * `guidance(scope)` evaluates the native tool guidance sections in the same
 * scope as DSH's system-prompt renderer. Omit `scope` for the global view.
 * `definitions` includes the five callable tools and actual `pwsh` definition.
 * `surface` labels package versions, all six definitions, the five callable
 * tools, and the schema-capture configuration. The pwsh stub is never invoked.
 *
 * @param {{modules?: string, root?: string}} options
 * @returns {Promise<{definitions: object[], callableTools: string[], project: (definition: object) => object, guidance: (scope?: unknown) => string, call: (name: string, args: object) => Promise<{text: string, value: unknown}>, close: () => Promise<void>, modules: string, root: string, surface: object, pwsh: {status: 'available', path: string} | {status: 'missing'}}>}
 */
export async function createNativeParityHost({ modules, root, nativeMode = PWSH_SCHEMA_MODE } = {}) {
  const modulesRoot = resolveHostModules(modules)
  const ownsRoot = root === undefined
  const workspace = path.resolve(root ?? mkdtempSync(path.join(os.tmpdir(), 'dsh-native-parity-')))
  mkdirSync(workspace, { recursive: true })

  const [cordis, toolsSdk, fsSandbox, subprocessLocal, fsPlugin, searchPlugin, pwshPlugin] = await Promise.all([
    importPackage(modulesRoot, '@deepseek-ai/cordis'),
    importPackage(modulesRoot, '@deepseek-ai/dsh-tools'),
    importPackage(modulesRoot, '@deepseek-ai/dsh-fs-sandbox'),
    importPackage(modulesRoot, '@deepseek-ai/dsh-subprocess-local'),
    importPackage(modulesRoot, '@deepseek-ai/dsh-tool-fs'),
    importPackage(modulesRoot, '@deepseek-ai/dsh-tool-fs-search'),
    importPackage(modulesRoot, '@deepseek-ai/dsh-tool-pwsh'),
  ])

  const context = new cordis.Context()
  const prompt = makePromptService()
  context.provide('systemPrompt', prompt)
  context.provide('workingDirectory', {
    ensure: async agent => agent?.session?.header?.cwd ?? workspace,
  })
  const blockedShellOperation = () => { throw new Error('pwsh execution is disabled in the native parity host.') }
  context.provide('shell', {
    sandboxMode: nativeMode,
    resolve: blockedShellOperation,
    execute: blockedShellOperation,
  })
  context.provide('sandboxPolicy', {
    defaultMode: nativeMode,
    resolve: () => ({ mode: nativeMode, workspaceRoot: workspace }),
  })
  context.provide('shellEnv', { collect: blockedShellOperation })
  context.provide('jobs', Object.freeze({}))

  const forks = []
  let closed = false
  const close = async () => {
    if (closed) return
    closed = true
    for (const fork of forks.reverse()) {
      try { await fork.dispose?.() } catch { /* Continue tearing down the isolated host. */ }
    }
    if (ownsRoot) rmSync(workspace, { recursive: true, force: true })
  }

  try {
    forks.push(context.plugin(toolsSdk.ToolsService))
    if (existsSync(packageEntry(modulesRoot, '@deepseek-ai/dsh-tool-registry-native'))) {
      forks.push(context.plugin(await importPackage(modulesRoot, '@deepseek-ai/dsh-tool-registry-native')))
    }
    forks.push(context.plugin(fsSandbox.SandboxedFileSystem, { cwd: workspace }))
    forks.push(context.plugin(subprocessLocal.LocalSubprocessRuntime))
    await new Promise(resolve => setImmediate(resolve))

    forks.push(context.plugin(searchPlugin.default ?? searchPlugin, { sampleOverCapGlobResults: false }))
    forks.push(context.plugin(fsPlugin.default ?? fsPlugin, { readImage: false }))
    forks.push(context.plugin(pwshPlugin.default ?? pwshPlugin, PWSH_SCHEMA_CONFIG))
    await new Promise(resolve => setImmediate(resolve))

    const registry = context.get('tools')
    const definitions = DEFINITION_TOOLS.map(name => {
      const definition = registry?.get(name)
      if (!definition) throw new Error(`Installed DSH did not register its native ${name} tool.`)
      return definition
    })
    const byName = new Map(definitions
      .filter(definition => NATIVE_TOOLS.includes(definition.name))
      .map(definition => [definition.name, definition]))
    const project = typeof toolsSdk.projectToolSchema === 'function'
      ? definition => toolsSdk.projectToolSchema(definition, false)
      : typeof toolsSdk.ToolRuntime?.prototype?.schemaOf === 'function'
        ? definition => toolsSdk.ToolRuntime.prototype.schemaOf.call(registry, definition)
        : () => { throw new Error('Installed DSH SDK has no supported tool schema projector.') }
    const registeredTools = [...(registry.visible?.() ?? registry.view().visible).keys()].sort()
    const pwshDefinition = definitions.find(definition => definition.name === 'pwsh')
    const backgroundSchemaField = Boolean(pwshDefinition?.parameters?.properties?.run_in_background)
    const surface = {
      packages: {
        '@deepseek-ai/cordis': readPackageVersion(modulesRoot, '@deepseek-ai/cordis'),
        '@deepseek-ai/dsh-tools': readPackageVersion(modulesRoot, '@deepseek-ai/dsh-tools'),
        '@deepseek-ai/dsh-fs-sandbox': readPackageVersion(modulesRoot, '@deepseek-ai/dsh-fs-sandbox'),
        '@deepseek-ai/dsh-tool-fs': readPackageVersion(modulesRoot, '@deepseek-ai/dsh-tool-fs'),
        '@deepseek-ai/dsh-tool-fs-search': readPackageVersion(modulesRoot, '@deepseek-ai/dsh-tool-fs-search'),
        '@deepseek-ai/dsh-tool-pwsh': readPackageVersion(modulesRoot, '@deepseek-ai/dsh-tool-pwsh'),
      },
      parityTools: [...NATIVE_TOOLS],
      definitionTools: [...DEFINITION_TOOLS],
      callableTools: [...NATIVE_TOOLS],
      registeredTools,
      otherTools: registeredTools.filter(name => !DEFINITION_TOOLS.includes(name)),
      pwshRegistration: {
        callable: false,
        config: { ...PWSH_SCHEMA_CONFIG },
        configSource: 'explicitly materialized dsh-tool-pwsh Config defaults',
        backgroundEnabled: PWSH_SCHEMA_CONFIG.enableRunInBackground,
        backgroundSchemaField,
        jobsProvider: 'schema-only stub to capture the jobs-enabled definition',
        sandboxMode: nativeMode,
        sandboxModeSource: 'explicit DSH session policy fixture',
      },
    }
    const guidanceSections = prompt.sections.filter(section =>
      ['tool:read', 'tool:write', 'tool:edit', 'tool:glob', 'tool:grep', 'tool:pwsh'].includes(section.name),
    )

    let invocation = 0
    const call = async (name, args) => {
      if (closed) throw new Error('Native parity host is closed.')
      const definition = byName.get(name)
      if (!definition) throw new Error(`Unknown native parity tool: ${name}`)
      if (args === null || typeof args !== 'object' || Array.isArray(args)) {
        throw new TypeError(`${name} arguments must be an object.`)
      }
      const controller = new AbortController()
      const agent = {
        session: {
          header: { cwd: workspace, id: 'native-parity-host' },
          mode: nativeMode,
        },
      }
      const value = await definition.execute(args, { name, token: Symbol(name),
        agent,
        signal: controller.signal,
        callId: `native-parity-${++invocation}`,
        arguments: args,
      })
      if (value && typeof value === 'object' && typeof value.error === 'string') {
        throw new Error(value.error)
      }
      return { text: renderText(definition.output.render(args, value)), value }
    }

    const guidance = scope => [...guidanceSections]
      .sort((left, right) => (left.order ?? 0) - (right.order ?? 0))
      .map(section => typeof section.text === 'function' ? section.text({ scope }) : section.text)
      .filter(text => typeof text === 'string' && text.trim())
      .join('\n\n')

    return {
      context, prompt, registry, forks,
      definitions,
      callableTools: [...NATIVE_TOOLS],
      project,
      guidance,
      call,
      close,
      modules: modulesRoot,
      root: workspace,
      surface,
      pwsh: detectPowerShell(),
    }
  } catch (error) {
    await close()
    throw error
  }
}

function detectPowerShell() {
  if (process.platform !== 'win32') return { status: 'missing' }
  const pathEntries = (process.env.Path ?? process.env.PATH ?? '').split(path.delimiter)
  const candidates = pathEntries.filter(Boolean).map(entry =>
    path.join(entry.replace(/^"|"$/g, ''), 'pwsh.exe'),
  )
  for (const programFiles of [process.env.ProgramFiles, process.env['ProgramFiles(x86)']]) {
    if (programFiles) candidates.push(path.join(programFiles, 'PowerShell', '7', 'pwsh.exe'))
  }
  const found = candidates.find(existsSync)
  return found ? { status: 'available', path: found } : { status: 'missing' }
}

function parseCli(args) {
  const options = {}
  for (let index = 0; index < args.length; index++) {
    const key = args[index]
    if (key !== '--host' && key !== '--root') throw new Error(`Unknown argument: ${key}`)
    const value = args[++index]
    if (!value) throw new Error(`Missing value after ${key}`)
    options[key === '--host' ? 'modules' : 'root'] = value
  }
  return options
}

if (process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  const host = await createNativeParityHost(parseCli(process.argv.slice(2)))
  try {
    console.log(`modules: ${host.modules}`)
    console.log(`workspace: ${host.root}`)
    console.log(`surface: ${Object.entries(host.surface.packages).map(([name, version]) => `${name}@${version}`).join(' + ')}`)
    console.log(`definition tools (${host.definitions.length}): ${host.surface.definitionTools.join(', ')}`)
    console.log(`callable tools (${host.callableTools.length}): ${host.callableTools.join(', ')}`)
    console.log(`pwsh schema config: ${JSON.stringify(host.surface.pwshRegistration)}`)
    console.log(`all registered tools: ${host.surface.registeredTools.join(', ') || '(none)'}`)
    if (host.surface.otherTools.length) console.log(`other tools: ${host.surface.otherTools.join(', ')}`)
    console.log(`pwsh: ${host.pwsh.status}${host.pwsh.path ? ` (${host.pwsh.path})` : ''}; detection only`)
    console.log('guidance:')
    console.log(host.guidance() || '(no guidance in the global scope)')
  } finally {
    await host.close()
  }
}
