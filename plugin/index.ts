/**
 * dsh-forge-ng cordis glue: four static tools over the forge-core sidecar.
 * Every tool is registered once at mount; discovery packs and per-agent tool
 * admission are gone, so the model-visible tools[] stays constant.
 *
 * @module dsh-forge-ng
 */
import type { Context } from '@deepseek-ai/cordis'
import { Sidecar } from './sidecar.ts'
import { createEditTool, createQueryTool } from './tools.ts'
import { createOpsTool } from './tools-ops.ts'
import { forgetRevisionsForAgent } from './requests.ts'
import { createProjectDiagnostics } from './project-diagnostics.ts'
import { installBuiltinWrites, type BuiltinWritesHost } from './builtin-writes.ts'
import { createExecutionGuard, type ForgeFileSystem, type ForgeFsEvents, type ForgePolicyService } from './execution.ts'
import { defineForgeTool } from './host.ts'
import { createReadDedup, type ReadDedupHost } from './read-dedup.ts'
import { resolveConfig, Config, type NgConfig } from './config.ts'
import { resolveBashPath, resolveFbrRoot } from './bash-path.ts'
import { createBashOutputStore, createBashTool } from './tools-bash.ts'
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
  const fbrRoot = resolveFbrRoot(config.fbrRoot)
  const hasBash = Boolean(bashPath || fbrRoot)
  const bashOutputs = createBashOutputStore()
  const bash = createBashTool(bashPath ?? '', { get: getService, outputStore: bashOutputs, fbrRoot })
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

  const register = (factory: { name: string } & Record<string, unknown>) => {
    // forge_bash runs under the host's subprocess sandbox instead of the file
    // mutation guard; every other tool resolves its target through the guard.
    const original = defineForgeTool(factory as never, factory.name === 'forge_bash' ? undefined : guard, { fs: host.fs, events: host })
    const definition = readDedup?.wrap(original) ?? original
    owned.set(factory.name, definition)
    return host.tools.register(definition)
  }

  yield register(createEditTool(sidecar, { workdirOf }, ledgerServices))
  yield register(createQueryTool(sidecar, { workdirOf }, ledgerServices, name => optionalService(host, name), bashOutputs))
  yield register(createOpsTool(sidecar, ledgerServices))
  if (hasBash) {
    yield register(bash)
  } else {
    host.logger?.warn('dsh-forge-ng: Bash was not found; forge_bash is not registered. Set config.bashPath to its executable.')
  }
  if (hasBash || projectDiagnostics) yield () => bashOutputs.dispose()
  yield () => { owned.clear() }
  if (host.on) {
    const off = host.on('internal/dispatch', (_type: unknown, event: string, args: any[]) => {
      if (event !== 'agent/disposed') return
      const agent = args[0]?.agent as NonNullable<ForgeExec['agent']> | undefined
      if (agent) {
        forgetRevisionsForAgent(sidecar, agent)
        bashOutputs.disposeForAgent(agent)
      }
    }, { global: true, prepend: true })
    if (typeof off === 'function') yield off
  }

  // Hide replaced file tools and pwsh (when forge_bash is available) per agent
  // scope, reversible on disposal.
  const builtinWrites = installBuiltinWrites(host as unknown as BuiltinWritesHost, config, owned)
  yield () => builtinWrites.dispose()

  if (host.systemPrompt?.section) {
    const text = createNgGuidance(hasBash)
    const removeSection = host.systemPrompt.section({ name: NG_GUIDANCE_SECTION, order: NG_GUIDANCE_ORDER, text })
    yield () => removeSection?.()
  } else {
    host.logger?.warn('dsh-forge-ng: systemPrompt service absent; guidance not registered')
  }

  if (config.statusCommand && host.commands) {
    yield host.commands.register(createNgStatusCommand(
      sidecar, [...owned.keys()], config, builtinWrites,
    ))
  }
}

function createNgStatusCommand(
  sidecar: Sidecar,
  toolNames: string[],
  config: NgConfig,
  builtinWrites: ReturnType<typeof installBuiltinWrites>,
) {
  return {
    name: 'forge-ng-status',
    description: '查看 dsh-forge-ng 引擎状态（sidecar 连通性、静态工具面、内置隐藏）。',
    // No `input`: the host rejects an empty hint (dsh-commands normalizeDefinition),
    // and a no-arg command needs none.
    async handler(): Promise<{ kind: 'success'; text: string }> {
      const alive = await sidecar.ping()
      const lines = [
        `dsh-forge-ng ${alive ? 'sidecar: connected' : 'sidecar: UNAVAILABLE（检查 rust_indexer/target/release 构建）'}`,
        `工具加载：恒定静态注册（无 forge_discover）`,
        `静态工具：${toolNames.length}（${toolNames.join(' / ')}）`,
        builtinWrites.status(),
        `重复读取去重：${config.deduplicateReads ? '开启（需要当前模型请求中的原文证据）' : '关闭'}`,
        '协议：forge-core v2（docs/ng-rewrite-spec.md §2）',
      ]
      return { kind: 'success' as const, text: lines.join('\n') }
    },
  }
}
