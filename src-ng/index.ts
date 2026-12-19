/**
 * dsh-forge-ng cordis glue: focused retrieval, editing and governance tools over the
 * forge-core sidecar, built-in hiding, one compact
 * guidance section, one status command. Mounted by the bundle patch as a
 * host-plane insert (same shape as the old forge). apply is a generator; every
 * yield is a disposable (plain functions get new-constructed and dropped).
 *
 * @module dsh-forge-ng
 */
import type { Context } from '@deepseek-ai/cordis'
import { Sidecar } from './sidecar.ts'
import {
  createSearchTool, createReadTool, createDocumentReadTool, createEditTool,
  createReplaceTool, createEditChoiceTool, createSymbolsTool, createEditLinesTool, createEditSymbolTool,
} from './tools.ts'
import { createFileOpsTool } from './tools-file-ops.ts'
import { createGovernanceTools } from './govern-pack.ts'
import { createDiscovery, type ForgePack } from './discovery.ts'
import { installBuiltinWrites, type BuiltinWritesHost } from './builtin-writes.ts'
import { createExecutionGuard, type ForgeFileSystem, type ForgeFsEvents, type ForgePolicyService } from './execution.ts'
import { defineForgeTool } from './host.ts'
import { createReadDedup, type ReadDedupHost } from './read-dedup.ts'
import { resolveConfig, Config, type NgConfig } from './config.ts'
import { resolveBashPath } from './bash-path.ts'
import { createBashTool } from './tools-bash.ts'
import { workdirOf, type ForgeExec, type WorkingDirectories } from './exec.ts'
import { createNgGuidance, NG_GUIDANCE_SECTION, NG_GUIDANCE_ORDER } from './guidance.ts'
import type { DshLedgerServices } from './ledger-origin.ts'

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
    visible?(agent?: unknown): Map<string, unknown> | undefined
    names?(agent?: unknown): { restrictable: Set<string>; known?: Set<string> } | undefined
    restrict?(filter: { deny: string[] }): () => void
  }
  commands: { register(definition: unknown): (() => void) | void }
}

function optionalService<T>(host: NgHostContext, name: string): T | undefined {
  try { return (typeof host.get === 'function' ? host.get(name) : undefined) as T | undefined }
  catch { return undefined }
}

export async function* apply(ctx: Context & NgHostContext, rawConfig?: unknown) {
  // Config arrives as apply's second argument (cordis convention). Reading
  // ctx.config throws "cannot get property without inject" on the host proxy.
  const config: NgConfig = resolveConfig(rawConfig)
  const host = ctx as unknown as NgHostContext
  const ledgerServices: DshLedgerServices = {
    agentTeams: optionalService(host, 'agentTeams') as DshLedgerServices['agentTeams'],
  }
  const sidecar = new Sidecar(config.sidecarPath ?? Sidecar.defaultBinary())
  yield () => sidecar.dispose()

  const guard = createExecutionGuard(host.fs, host, optionalService<ForgePolicyService>(host, 'sandboxPolicy'), optionalService<WorkingDirectories>(host, 'workingDirectory'))
  const owned = new Map<string, unknown>()
  const readDedup = config.deduplicateReads ? createReadDedup(host as unknown as ReadDedupHost) : undefined
  if (readDedup) yield () => readDedup.dispose()

  type Agent = NonNullable<ForgeExec['agent']>
  const packTools = new Map<string, { pack: ForgePack; definition: unknown }>()
  const activated = new Map<Agent, Map<string, () => void>>()
  const scopedTools = (agent: Agent) => {
    try {
      const tools = agent.ctx?.get?.('tools') as { register?(definition: unknown): (() => void) | void } | undefined
      return tools && typeof tools.register === 'function' ? tools : undefined
    } catch { return undefined }
  }
  // Optional pack tools live in each caller's own agent scope once discovered;
  // the host composes visible(scope) for the next model step.
  const activate = (agent: Agent, pack: ForgePack, name: string): boolean => {
    const entry = packTools.get(name)
    if (!entry || entry.pack !== pack) return false
    const current = activated.get(agent)
    if (current?.has(name)) return true
    const tools = scopedTools(agent)
    if (!tools) return false
    try {
      const dispose = tools.register!(entry.definition)
      const disposers = current ?? new Map<string, () => void>()
      disposers.set(name, typeof dispose === 'function' ? dispose : () => {})
      activated.set(agent, disposers)
      return true
    } catch { return false }
  }
  const releaseAgent = (agent: Agent) => {
    const disposers = activated.get(agent)
    if (!disposers) return
    activated.delete(agent)
    for (const dispose of disposers.values()) { try { dispose() } catch { /* host owns scope disposal */ } }
  }
  // The 0.3 scoped registry exposes visible()/names(); older hosts keep the static surface.
  const dynamic = typeof host.tools.visible === 'function' && typeof host.tools.names === 'function'
  const discovery = dynamic ? createDiscovery(activate) : undefined
  const register = (factory: { name: string } & Record<string, unknown>, pack?: ForgePack) => {
    const original = defineForgeTool(factory as never, factory.name === 'forge_discover' ? undefined : guard, { fs: host.fs, events: host })
    const definition = readDedup?.wrap(original) ?? original
    owned.set(factory.name, definition)
    if (pack && discovery) {
      packTools.set(factory.name, { pack, definition })
      discovery.declare(pack, factory.name)
      return
    }
    return host.tools.register(definition)
  }
  yield register(createSearchTool(sidecar, { workdirOf }))
  yield register(createReadTool(sidecar, { workdirOf }))
  if (discovery) yield register(createDocumentReadTool(sidecar, { workdirOf }), 'documents')
  else yield register(createDocumentReadTool(sidecar, { workdirOf }))
  yield register(createEditTool(sidecar, { workdirOf }, ledgerServices))
  yield register(createEditLinesTool(sidecar, ledgerServices))
  if (discovery) yield register(createEditSymbolTool(sidecar, ledgerServices), 'symbol_edit')
  else yield register(createEditSymbolTool(sidecar, ledgerServices))
  yield register(createReplaceTool(sidecar, ledgerServices))
  yield register(createEditChoiceTool(sidecar, ledgerServices))
  if (discovery) yield register(createFileOpsTool(sidecar, ledgerServices), 'file_ops')
  else yield register(createFileOpsTool(sidecar, ledgerServices))
  yield register(createSymbolsTool(sidecar, { workdirOf }))
  for (const factory of createGovernanceTools(sidecar, ledgerServices)) {
    if (discovery) yield register(factory, 'governance')
    else yield register(factory)
  }
  if (discovery) yield register(discovery.tool)
  const bashPath = resolveBashPath(config.bashPath)
  if (bashPath) {
    yield register(createBashTool(bashPath, host))
  } else {
    host.logger?.warn('dsh-forge-ng: Bash was not found; forge_bash is not registered. Set config.bashPath to its executable.')
  }
  yield () => { owned.clear() }
  if (discovery && host.on) {
    const off = host.on('internal/dispatch', (_type: unknown, event: string, args: any[]) => {
      if (event !== 'agent/disposed') return
      const agent = args[0]?.agent as Agent | undefined
      if (agent) releaseAgent(agent)
    }, { global: true, prepend: true })
    if (typeof off === 'function') yield off
  }
  yield () => { for (const agent of [...activated.keys()]) releaseAgent(agent) }

  // Hide replaced file tools and pwsh (when forge_bash is available) per agent
  // scope, reversible on disposal.
  const builtinWrites = installBuiltinWrites(host as unknown as BuiltinWritesHost, config, owned)
  yield () => builtinWrites.dispose()

  if (host.systemPrompt?.section) {
    const text = createNgGuidance(Boolean(discovery), Boolean(bashPath))
    const removeSection = host.systemPrompt.section({ name: NG_GUIDANCE_SECTION, order: NG_GUIDANCE_ORDER, text })
    yield () => removeSection?.()
  } else {
    host.logger?.warn('dsh-forge-ng: systemPrompt service absent; guidance not registered')
  }

  if (config.statusCommand && host.commands) {
    yield host.commands.register(createNgStatusCommand(sidecar, [...owned.keys()], Boolean(discovery), config))
  }
}

function createNgStatusCommand(sidecar: Sidecar, toolNames: string[], dynamic: boolean, config: NgConfig) {
  return {
    name: 'forge-ng-status',
    description: '查看 dsh-forge-ng 引擎状态（sidecar 连通性、常驻工具面、内置隐藏）。',
    // No `input`: the host rejects an empty hint (dsh-commands normalizeDefinition),
    // and a no-arg command needs none.
    async handler(): Promise<{ kind: 'success'; text: string }> {
      const alive = await sidecar.ping()
      const lines = [
        `dsh-forge-ng ${alive ? 'sidecar: connected' : 'sidecar: UNAVAILABLE（检查 rust_indexer/target/release 构建）'}`,
        `工具发现：${dynamic ? '按需加载（forge_discover）' : '当前宿主不支持按步准入，直接注册全部工具'}`,
        `已注册工具：${toolNames.length}（${toolNames.join(' / ')}）`,
        `重复读取去重：${config.deduplicateReads ? '开启（需要当前模型请求中的原文证据）' : '关闭'}`,
        '协议：forge-core v2（docs/ng-rewrite-spec.md §2）',
      ]
      return { kind: 'success' as const, text: lines.join('\n') }
    },
  }
}
