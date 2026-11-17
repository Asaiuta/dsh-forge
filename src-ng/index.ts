/**
 * dsh-forge-ng cordis glue (cutover version): five resident tools + the
 * governance stub over the forge-core sidecar, built-in hiding, one compact
 * guidance section, one status command. Mounted by the bundle patch as a
 * host-plane insert (same shape as the old forge). apply is a generator; every
 * yield is a disposable (plain functions get new-constructed and dropped).
 *
 * Self-contained: no imports from the old src/.
 *
 * @module dsh-forge-ng
 */
import type { Context } from '@deepseek-ai/cordis'
import { Sidecar } from './sidecar.ts'
import { createSearchTool, createReadTool, createEditTool, createSymbolsTool } from './tools.ts'
import { createFileOpsTool } from './tools-file-ops.ts'
import { createGovernTool } from './discovery.ts'
import { mountGovernPack, type PackHost } from './govern-pack.ts'
import { installBuiltinWrites, type BuiltinWritesHost } from './builtin-writes.ts'
import { createExecutionGuard, type ForgeFileSystem, type ForgeFsEvents, type ForgePolicyService } from './execution.ts'
import { defineForgeTool } from './host.ts'
import { createReadDedup, type ReadDedupHost } from './read-dedup.ts'
import { resolveConfig, Config, type NgConfig } from './config.ts'
import { workdirOf, type WorkingDirectories } from './exec.ts'
import { NG_GUIDANCE, NG_GUIDANCE_SECTION, NG_GUIDANCE_ORDER } from './guidance.ts'

export const name = 'dsh-forge-ng'
export { Config }

export const inject = ['tools', 'commands', 'fs', 'systemPrompt'] as const

interface NgHostContext extends ForgeFsEvents {
  fs?: ForgeFileSystem
  get?(name: string): unknown
  systemPrompt?: { section(section: { name: string; order: number; text: string }): () => void }
  logger?: { warn(message: string): void }
  on?(event: string, listener: (...args: never[]) => unknown, options?: { global?: boolean; prepend?: boolean }): (() => void) | void
  tools: {
    register(definition: unknown): (() => void) | void
    get?(name: string, scope?: unknown): unknown
    view?(agent: unknown): { visible: Map<string, unknown>; restrictableNames: Set<string>; registrations: Map<string, { when?: unknown }> } | undefined
    restrict?(filter: { deny: string[] }): () => void
  }
  commands: { register(definition: unknown): (() => void) | void }
}

function optionalService<T>(host: NgHostContext, name: string): T | undefined {
  return (typeof host.get === 'function' ? host.get(name) : undefined) as T | undefined
}

export async function* apply(ctx: Context & NgHostContext, rawConfig?: unknown) {
  // Config arrives as apply's second argument (cordis convention). Reading
  // ctx.config throws "cannot get property without inject" on the host proxy.
  const config: NgConfig = resolveConfig(rawConfig)
  const host = ctx as unknown as NgHostContext
  const sidecar = new Sidecar(config.sidecarPath ?? Sidecar.defaultBinary())
  yield () => sidecar.dispose()

  const guard = createExecutionGuard(host.fs, host, optionalService<ForgePolicyService>(host, 'sandboxPolicy'), optionalService<WorkingDirectories>(host, 'workingDirectory'))
  const owned = new Map<string, unknown>()
  const readDedup = config.deduplicateReads ? createReadDedup(host as unknown as ReadDedupHost) : undefined
  if (readDedup) yield () => readDedup.dispose()
  const register = (factory: { name: string } & Record<string, unknown>) => {
    const original = defineForgeTool(factory as never, guard, { fs: host.fs, events: host })
    const definition = readDedup?.wrap(original) ?? original
    owned.set(factory.name, definition)
    host.tools.register(definition)
  }
  register(createSearchTool(sidecar, { workdirOf }))
  register(createReadTool(sidecar, { workdirOf }))
  register(createEditTool(sidecar, { workdirOf }))
  register(createFileOpsTool(sidecar))
  register(createSymbolsTool(sidecar, { workdirOf }))
  if (config.governPack) {
    register(createGovernTool(sidecar))
    // Conditional mounting: the four full schemas stay invisible until a
    // forge_govern call selects the pack (host `register(def, { when })`).
    // An old host without the options form falls back to stub-only forwarding.
    const mounted = mountGovernPack(host as unknown as PackHost, sidecar, guard)
    if (typeof mounted === 'function') yield () => mounted()
  }
  yield () => { owned.clear() }

  // Hide the built-ins forge_* replaces (read/glob/grep/edit/write) per agent
  // scope, reversible on disposal — same mechanism as the old plugin.
  const builtinWrites = installBuiltinWrites(host as unknown as BuiltinWritesHost, config, owned)
  yield () => builtinWrites.dispose()

  if (host.systemPrompt?.section) {
    const removeSection = host.systemPrompt.section({ name: NG_GUIDANCE_SECTION, order: NG_GUIDANCE_ORDER, text: NG_GUIDANCE })
    yield () => removeSection?.()
  } else {
    host.logger?.warn('dsh-forge-ng: systemPrompt service absent; guidance not registered')
  }

  if (config.statusCommand && host.commands) {
    yield host.commands.register(createNgStatusCommand(sidecar, owned.size, config))
  }
}

function createNgStatusCommand(sidecar: Sidecar, toolCount: number, config: NgConfig) {
  return {
    name: 'forge-ng-status',
    description: '查看 dsh-forge-ng 引擎状态（sidecar 连通性、常驻工具面、内置隐藏）。',
    // No `input`: the host rejects an empty hint (dsh-commands normalizeDefinition),
    // and a no-arg command needs none.
    async handler(): Promise<{ kind: 'success'; text: string }> {
      const alive = await sidecar.ping()
      const lines = [
        `dsh-forge-ng ${alive ? 'sidecar: connected' : 'sidecar: UNAVAILABLE（检查 rust_indexer/target/release 构建）'}`,
        `常驻工具：${toolCount}（forge_search / forge_read / forge_edit / forge_file / forge_symbols${toolCount > 5 ? ' + forge_govern' : ''}）`,
        `重复读取去重：${config.deduplicateReads ? '开启（需要当前模型请求中的原文证据）' : '关闭'}`,
        '协议：forge-core v2（docs/ng-rewrite-spec.md §2）',
      ]
      return { kind: 'success' as const, text: lines.join('\n') }
    },
  }
}
