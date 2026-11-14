/**
 * dsh-forge-ng cordis glue: four resident tools + the governance stub over the
 * forge-core sidecar, one compact guidance section, one status command.
 * Mounted by the bundle patch as a host-plane insert (same shape as the old
 * forge). apply is a generator; every yield is a disposable (see the old
 * plugin's lifecycle note — plain functions get new-constructed and dropped).
 *
 * Staging: defineForgeTool / execution guard / param hygiene are imported from
 * the old src/ until cutover moves them here (spec §3).
 *
 * @module dsh-forge-ng
 */
import { defineForgeTool } from '../src/host.ts'
import { createExecutionGuard, type ForgeFileSystem, type ForgeFsEvents, type ForgePolicyService } from '../src/execution.ts'
import type { Context } from '@deepseek-ai/cordis'
import { Sidecar } from './sidecar.ts'
import { createSearchTool, createReadTool, createEditTool, createSymbolsTool } from './tools.ts'
import { createGovernTool } from './discovery.ts'
import { resolveConfig, Config, type NgConfig } from './config.ts'
import { NG_GUIDANCE, NG_GUIDANCE_SECTION, NG_GUIDANCE_ORDER } from './guidance.ts'

export const name = 'dsh-forge-ng'
export { Config }

export const inject = ['tools', 'commands', 'fs', 'systemPrompt'] as const

interface NgHostContext extends ForgeFsEvents {
  fs?: ForgeFileSystem
  get?(name: string): unknown
  systemPrompt?: { section(section: { name: string; order: number; text: string }): () => void }
  logger?: { warn(message: string): void }
  tools: { register(definition: unknown): (() => void) | void }
  commands: { register(definition: unknown): (() => void) | void }
}

function optionalService<T>(host: NgHostContext, name: string): T | undefined {
  return (typeof host.get === 'function' ? host.get(name) : undefined) as T | undefined
}

export async function* apply(ctx: Context & NgHostContext) {
  const rawConfig = (ctx as unknown as { config?: Record<string, unknown> }).config
  const config: NgConfig = resolveConfig(rawConfig)
  const host = ctx as unknown as NgHostContext
  const sidecar = new Sidecar(config.sidecarPath ?? Sidecar.defaultBinary())
  yield () => sidecar.dispose()

  const guard = createExecutionGuard(host.fs, host, optionalService<ForgePolicyService>(host, 'sandboxPolicy'))
  const registered: unknown[] = []
  const register = (factory: unknown) => {
    const definition = defineForgeTool(factory as never, guard, { fs: host.fs, events: host })
    registered.push(definition)
    host.tools.register(definition)
  }
  register(createSearchTool(sidecar, { workdirOf: workdirOfCompat }))
  register(createReadTool(sidecar, { workdirOf: workdirOfCompat }))
  register(createEditTool(sidecar, { workdirOf: workdirOfCompat }))
  register(createSymbolsTool(sidecar, { workdirOf: workdirOfCompat }))
  if (config.governPack) register(createGovernTool(sidecar))
  yield () => { for (const definition of registered) { /* tool disposers are owned by the host registry */ } }

  if (host.systemPrompt?.section) {
    const removeSection = host.systemPrompt.section({ name: NG_GUIDANCE_SECTION, order: NG_GUIDANCE_ORDER, text: NG_GUIDANCE })
    yield () => removeSection?.()
  } else {
    host.logger?.warn('dsh-forge-ng: systemPrompt service absent; guidance not registered')
  }

  if (config.statusCommand && host.commands) {
    host.commands.register(createNgStatusCommand(sidecar, registered.length))
  }
}

/** Local alias so tool factories need no import from the old core. */
function workdirOfCompat(exec: { agent?: { session?: { header?: { cwd?: string } } } } | undefined): string {
  return exec?.agent?.session?.header?.cwd ?? process.cwd()
}

function createNgStatusCommand(sidecar: Sidecar, toolCount: number) {
  return {
    name: 'forge-ng-status',
    description: '查看 dsh-forge-ng 引擎状态（sidecar 连通性、常驻工具面）。',
    input: { hint: '' },
    async handler(): Promise<{ text: string }> {
      const alive = await sidecar.ping()
      const lines = [
        `dsh-forge-ng ${alive ? 'sidecar: connected' : 'sidecar: UNAVAILABLE（检查 rust_indexer/target/release 构建）'}`,
        `常驻工具：${toolCount}（forge_search / forge_read / forge_edit / forge_symbols${toolCount > 4 ? ' + forge_govern' : ''}）`,
        '协议：forge-core v2（docs/ng-rewrite-spec.md §2）',
      ]
      return { text: lines.join('\n') }
    },
  }
}
