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
import { Sidecar } from '../src/sidecar.ts'
import {
  createEditTool, createQueryTool, createResolveTool, createProjectTool,
} from './tools.ts'
import { createFileOpsTool } from './tools-file-ops.ts'
import { createGovernanceTools } from './govern-pack.ts'
import { createDiscovery, type ForgePack } from './discovery.ts'
import { forgetRevisions } from './revision-refs.ts'
import { createVerifyTool } from './verify.ts'
import { createProjectDiagnostics } from './project-diagnostics.ts'
import { installBuiltinWrites, type BuiltinWritesHost } from './builtin-writes.ts'
import { createExecutionGuard, type ForgeFileSystem, type ForgeFsEvents, type ForgePolicyService } from './execution.ts'
import { defineForgeTool } from './host.ts'
import { createReadDedup, type ReadDedupHost } from './read-dedup.ts'
import { resolveConfig, Config, type NgConfig } from './config.ts'
import { resolveBashPath } from './bash-path.ts'
import { createBashOutputTool, createBashTool, disposeBashOutputs, disposeBashOutputsForAgent, hasBashOutputsForAgent } from './tools-bash.ts'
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

  const executionGuard = createExecutionGuard(host.fs, host, optionalService<ForgePolicyService>(host, 'sandboxPolicy'), optionalService<WorkingDirectories>(host, 'workingDirectory'))
  const getService = (name: string) => optionalService(host, name)
  const bashPath = resolveBashPath(config.bashPath)
  const bash = createBashTool(bashPath ?? '', { get: getService, admitOutputReader: agent => admitOutputReader(agent) })
  const projectDiagnostics = config.diagnosticsRoot && createProjectDiagnostics(config.diagnosticsRoot, bash.runProgram)
  const guard: typeof executionGuard = async (...args) => {
    const exec = await executionGuard(...args)
    exec.verificationIndexer = sidecar
    if (projectDiagnostics) exec.projectDiagnostics = projectDiagnostics
    return exec
  }
  const owned = new Map<string, unknown>()
  const readDedup = config.deduplicateReads ? createReadDedup(host as unknown as ReadDedupHost) : undefined
  if (readDedup) yield () => readDedup.dispose()

  type Agent = NonNullable<ForgeExec['agent']>
  const packTools = new Map<string, { pack: ForgePack; definition: unknown }>()
  type Registrations = Map<string, (() => void) | undefined>
  const activated = new Map<Agent, Registrations>()
  const scopedTools = (agent: Agent) => {
    try {
      const tools = agent.ctx?.get?.('tools') as { register?(definition: unknown): (() => void) | void } | undefined
      return tools && typeof tools.register === 'function' ? tools : undefined
    } catch { return undefined }
  }
  // Optional pack tools live in each caller's own agent scope once discovered;
  // the host composes visible(scope) for the next model step.
  const registerScoped = (agent: Agent, name: string, definition: unknown): boolean => {
    const current = activated.get(agent)
    if (current?.has(name)) return true
    const tools = scopedTools(agent)
    if (!tools) return false
    try {
      const dispose = tools.register!(definition)
      const disposers: Registrations = current ?? new Map()
      disposers.set(name, typeof dispose === 'function' ? dispose : undefined)
      activated.set(agent, disposers)
      return true
    } catch { return false }
  }
  const activate = (agent: Agent, pack: ForgePack, name: string): boolean => {
    const entry = packTools.get(name)
    return entry?.pack === pack && registerScoped(agent, name, entry.definition)
  }
  // The 0.3 scoped registry exposes visible()/names(); older hosts keep the static surface.
  const dynamic = typeof host.tools.visible === 'function' && typeof host.tools.names === 'function'
  const discovery = dynamic ? createDiscovery(activate) : undefined
  const releaseTools = (agent: Agent, atTurnEnd = false) => {
    discovery?.forget(agent)
    const disposers = activated.get(agent)
    if (!disposers) return
    for (const [name, dispose] of disposers) {
      // Bash result references outlive a turn. Registrations without a
      // disposer belong to the host and must not be registered twice.
      if (atTurnEnd && (!dispose || (name === 'forge_bash_output' && hasBashOutputsForAgent(agent)))) continue
      try { dispose?.() } catch {
        if (atTurnEnd) continue // Retry on disposal without double registration.
      }
      disposers.delete(name)
    }
    if (!disposers.size) activated.delete(agent)
  }
  const register = (factory: { name: string } & Record<string, unknown>, pack?: ForgePack) => {
    const original = defineForgeTool(factory as never, ['forge_discover', 'forge_bash_output'].includes(factory.name) ? undefined : guard, { fs: host.fs, events: host })
    const definition = readDedup?.wrap(original) ?? original
    if (discovery && (factory.name === 'forge_edit' || factory.name === 'forge_query')) {
      // Admit only on a real sidecar ticket, including a direct Query edit.
      // A restored session can also request the resolver through discovery.
      const execute = definition.execute
      definition.execute = async (args, exec) => {
        const value = await execute(args, exec)
        const result = value as { status?: string, ticket?: string, items?: unknown[], sources?: { op?: string, direct?: boolean }[] }
        const receipt = factory.name === 'forge_edit' ? result
          : result.sources?.some(s => s.op === 'stageEdit' && s.direct) ? result.items?.[0] as typeof result : undefined
        if (exec?.agent && receipt?.status === 'ticket' && receipt.ticket) activate(exec.agent, 'resolve', 'forge_resolve')
        return value
      }
    }
    owned.set(factory.name, definition)
    if (pack && discovery) {
      packTools.set(factory.name, { pack, definition })
      discovery.declare(pack, factory.name)
      return
    }
    return host.tools.register(definition)
  }
  yield register(createEditTool(sidecar, { workdirOf }, ledgerServices))
  yield register(createResolveTool(sidecar, ledgerServices), 'resolve')
  if (discovery) yield register(createFileOpsTool(sidecar, ledgerServices), 'file_ops')
  else yield register(createFileOpsTool(sidecar, ledgerServices))
  yield register(createQueryTool(sidecar, { workdirOf }, ledgerServices, name => optionalService(host, name)))
  for (const factory of createGovernanceTools(sidecar, ledgerServices)) {
    if (discovery) yield register(factory, 'governance')
    else yield register(factory)
  }
  yield register(createProjectTool(sidecar), 'project')
  if (discovery) yield register(discovery.tool)
  function admitOutputReader(agent: Agent) {
    if (!dynamic || activated.get(agent)?.has('forge_bash_output')) return
    registerScoped(agent, 'forge_bash_output', defineForgeTool(createBashOutputTool() as never))
  }
  if (bashPath) {
    yield register(bash)
    yield register(createVerifyTool(bash), 'verify')
    if (!dynamic) yield register(createBashOutputTool())
    yield () => disposeBashOutputs()
  } else {
    host.logger?.warn('dsh-forge-ng: Bash was not found; forge_bash is not registered. Set config.bashPath to its executable.')
  }
  yield () => { owned.clear() }
  if (host.on) {
    const off = host.on('internal/dispatch', (_type: unknown, event: string, args: any[]) => {
      // A turn includes all dependent tool steps. Never unload a pack at a
      // step boundary or invalidate a revision, ticket or saved command log.
      if (event === 'session/event' && args[0] && args[1]?.type === 'turn/end') {
        for (const agent of activated.keys()) if (agent.session === args[0]) releaseTools(agent, true)
        return
      }
      if (event !== 'agent/disposed') return
      const agent = args[0]?.agent as Agent | undefined
      if (agent) {
        forgetRevisions(agent)
        releaseTools(agent)
        disposeBashOutputsForAgent(agent)
      }
    }, { global: true, prepend: true })
    if (typeof off === 'function') yield off
  }
  yield () => { for (const agent of [...activated.keys()]) releaseTools(agent) }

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
    yield host.commands.register(createNgStatusCommand(
      sidecar, [...owned.keys()].filter(name => !packTools.has(name)), [...packTools.keys()], Boolean(discovery), config,
    ))
  }
}

function createNgStatusCommand(sidecar: Sidecar, toolNames: string[], deferred: string[], dynamic: boolean, config: NgConfig) {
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
        `常驻工具：${toolNames.length}（${toolNames.join(' / ')}）`,
        ...(deferred.length ? [`可发现工具：${deferred.length}（${deferred.join(' / ')}）`] : []),
        `重复读取去重：${config.deduplicateReads ? '开启（需要当前模型请求中的原文证据）' : '关闭'}`,
        '协议：forge-core v2（docs/ng-rewrite-spec.md §2）',
      ]
      return { kind: 'success' as const, text: lines.join('\n') }
    },
  }
}
