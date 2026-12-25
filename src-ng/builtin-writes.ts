/** Reversible, per-agent masks over inherited file and shell tools. Public SDK APIs only. */
import path from 'node:path'
import { canonicalTarget } from '../src/fs-paths.ts'
import { samePath, workdirOf, type ForgeExec } from './exec.ts'
import type { NgConfig } from './config.ts'
import type { ForgeFileSystem, ForgePolicyService } from './execution.ts'

type Agent = NonNullable<ForgeExec['agent']>
type Definition = { parameters?: { properties?: Record<string, unknown> } }
type ScopedView = { visible: Map<string, Definition>; restrictable: Set<string> }
interface Registry {
  getAll?(scope: unknown): Array<Definition & {name: string}>
  // 0.3 scoped registry (visible/names) with the 0.2 view() shape kept for older hosts.
  visible?(scope: unknown): Map<string, Definition> | undefined
  names?(scope: unknown): { restrictable?: Set<string> } | undefined
  view?(scope: unknown): { visible: Map<string, Definition>; restrictableNames: Set<string> } | undefined
  restrict?(filter: { deny: string[] }): () => void
}
export interface BuiltinWritesHost {
  get?(name: string): unknown
  tools: Registry
  on?(event: string, listener: (...args: any[]) => unknown, options?: { global?: boolean; prepend?: boolean }): (() => void) | void
}
function scopedView(tools: Registry, scope: unknown): ScopedView | undefined {
  if (typeof tools.visible === 'function' && typeof tools.names === 'function') {
    const visible = tools.visible(scope)
    const names = tools.names(scope)
    return visible instanceof Map && names?.restrictable instanceof Set ? { visible, restrictable: names.restrictable } : undefined
  }
  const view = tools.view?.(scope)
  return view && view.visible instanceof Map && view.restrictableNames instanceof Set
    ? { visible: view.visible, restrictable: view.restrictableNames } : undefined
}
const builtins = { edit: 'forge_edit', write: 'forge_edit', apply_patch: 'forge_edit', read: 'forge_query', glob: 'forge_query', grep: 'forge_query' } as const
const overlap = { ops_read_files: 'forge_query', ops_inspect_local_file: 'forge_query' } as const
const replacements = { ...builtins, ...overlap, pwsh: 'forge_bash' } as const
type Name = keyof typeof replacements
interface Mask { lift: () => void }
interface SharedCheckCache { cwd: string; mapped: string; ok: boolean }
interface Entry { masks: Map<Name, Mask>; reasons: Map<Name, string>; engineUnavailable?: boolean; sharedCheck?: SharedCheckCache }

const MAX_TRACKED_AGENTS = 128
const TRANSPORT_FAILURE_RE = /(?:forge-core.*(?:binary missing|exited|timed out|startup|disposed|invalid response|output closed|ENOENT|spawn)|(?:ENOENT|spawn).*forge-core)/i

/** Diagnostics share masking readiness; never create an index or write files. */
function providerReason(agent: Agent, mutates: boolean, entry: Entry): string | undefined {
  if (!agent.ctx) return 'agent services unavailable'
  const fs = agent.ctx.get('fs') as ForgeFileSystem | undefined
  if (!fs || !['resolve', 'processPath', 'processPathFromHostPath', 'stat'].every(key => typeof fs[key as keyof ForgeFileSystem] === 'function')) return 'shared-local filesystem unavailable'
  const cwd = path.resolve(workdirOf({ agent }))
  const mapped = fs.processPathFromHostPath(cwd)
  if (!mapped) return 'filesystem is not shared-local'
  const resolvedMapped = path.resolve(mapped)
  let sharedOk: boolean
  if (entry.sharedCheck && entry.sharedCheck.cwd === cwd && entry.sharedCheck.mapped === resolvedMapped) {
    sharedOk = entry.sharedCheck.ok
  } else {
    sharedOk = samePath(canonicalTarget(resolvedMapped), canonicalTarget(cwd))
    entry.sharedCheck = { cwd, mapped: resolvedMapped, ok: sharedOk }
  }
  if (!sharedOk) return 'filesystem is not shared-local'
  if (fs.sandboxMode !== undefined) {
    const policy = agent.ctx.get('sandboxPolicy') as ForgePolicyService | undefined
    if (!policy || !fs.checkedTarget || !fs.withLock) return 'sandbox mutation fence unavailable'
    // Forge honors the standing policy but does not yet request per-call grants.
    // Keep the host entry in confined sessions, so its approval path remains reachable.
    // Only a mutating replacement can need a grant: reading is never approved,
    // so the duplicate read schema is dead weight in every session mode.
    if (mutates && policy.resolve({ session: agent.session }).mode !== 'danger-full-access') return 'built-in sandbox escalation retained'
  }
  return undefined
}

export function installBuiltinWrites(host: BuiltinWritesHost, config: NgConfig, owned: ReadonlyMap<string, unknown>) {
  const entries = new Map<Agent, Entry>()
  const listeners: Array<() => void> = []
  let stopped = false, reconciling = false
  // Shell replacement is automatic whenever forge_bash is available in the
  // agent's registry, independently of the optional file-tool hiding policy.
  const maskedNames = (): Name[] => [
    ...(config.hideBuiltinTools ? Object.keys(builtins) : []),
    ...(config.preferForgeTools ? Object.keys(overlap) : []), 'pwsh',
  ] as Name[]
  const enabled = config.hideBuiltinTools || config.preferForgeTools || owned.has('forge_bash')
  const release = (entry: Entry, name: Name) => {
    const mask = entry.masks.get(name)
    if (mask) { mask.lift(); entry.masks.delete(name) }
  }
  const reconcile = (agent: Agent) => {
    // A partial agent object (no service lookup) is "not ready", never a throw:
    // this runs inside a host lifecycle listener, where an exception is a crash.
    if (!enabled || stopped || reconciling || typeof agent?.ctx?.get !== 'function') return
    reconciling = true
    let entry = entries.get(agent)
    if (!entry) {
      while (entries.size >= MAX_TRACKED_AGENTS) {
        const oldest = entries.entries().next().value as [Agent, Entry] | undefined
        if (!oldest) break
        entries.delete(oldest[0])
        for (const name of [...oldest[1].masks.keys()]) release(oldest[1], name)
      }
      entry = { masks: new Map<Name, Mask>(), reasons: new Map<Name, string>() }
      entries.set(agent, entry)
    }
    try {
      const scoped = agent.ctx.get('tools') as Registry | undefined
      const common = new Map<Name, string | undefined>()
      for (const mutates of [false, true]) {
        let reason: string | undefined
        try { reason = providerReason(agent, mutates, entry) } catch { reason = 'filesystem readiness unavailable' }
        for (const name of (mutates ? ['edit', 'write', 'apply_patch'] : ['read', 'glob', 'grep', ...Object.keys(overlap)]) as Name[]) common.set(name, reason)
      }
      // Restrict only in a native root that actually declares our reader. A
      // program root can expose different entries from the registered tools.
      let native: Set<unknown> | undefined
      if (config.preferForgeTools) {
        try {
          const definitions = host.tools.getAll?.(agent)
          if (definitions && !definitions.some(tool => tool.name === 'run_code')) native = new Set(definitions)
        } catch { /* Retain OPS when the root is unknown or switching. */ }
      }
      for (const name of maskedNames()) {
        let reason = name !== 'pwsh' && entry.engineUnavailable ? 'Forge engine unavailable; fallback retained' : common.get(name)
        try {
          const view = scopedView(host.tools, agent)
          const replacement = replacements[name]
          if (!view || !scoped?.restrict) reason = 'scoped restriction API unavailable'
          else if (!owned.has(replacement) || view.visible.get(replacement) !== owned.get(replacement)) reason = `${replacement} unavailable or conditional`
          else if (Object.hasOwn(overlap, name) && (!native?.has(owned.get('forge_query')) || (!entry.masks.has(name) && !native.has(view.visible.get(name))))) reason = 'native overlap unconfirmed'
          else if (!view.restrictable.has(name)) reason = view.visible.has(name) ? 'own-scope tool cannot be hidden' : 'built-in absent'
          if (reason) { release(entry, name); entry.reasons.set(name, reason); continue }
          // A visible shadow means the existing mask no longer hides this name.
          if (entry.masks.has(name) && !view!.visible.has(name)) { entry.reasons.set(name, 'hidden'); continue }
          release(entry, name)
          const latest = scopedView(host.tools, agent)
          if (!latest || !latest.visible.has(name)) { entry.reasons.set(name, 'already hidden by another plugin'); continue }
          const lift = scoped!.restrict!({ deny: [name] })
          entry.masks.set(name, { lift })
          const masked = scopedView(host.tools, agent)
          if (!masked || masked.visible.has(name)) {
            release(entry, name)
            entry.reasons.set(name, 'own-scope tool cannot be hidden')
          } else entry.reasons.set(name, 'hidden')
        } catch (error) {
          release(entry, name)
          entry.reasons.set(name, `restriction unavailable: ${error instanceof Error ? error.message : String(error)}`)
        }
      }
    } finally { reconciling = false }
  }
  const reconcileAll = () => {
    const agents = host.get?.('agents') as { list?(): Agent[] } | undefined
    for (const agent of new Set([...(agents?.list?.() ?? []), ...entries.keys()])) reconcile(agent)
  }
  if (enabled && host.on) {
    // Scoped tools/change does not reach ordinary host-plane listeners. This
    // observer runs synchronously, including before a step collects schemas.
    const off = host.on('internal/dispatch', (_type: unknown, event: string, args: any[]) => {
      if (stopped || reconciling) return
      if (event === 'tools/result') {
        const [exec, result] = args
        const agent = exec?.agent as Agent | undefined, entry = agent && entries.get(agent)
        if (!agent || !entry || !owned.has(exec.name) || exec.name === 'forge_bash') return
        const transportFailure = result?.isError && TRANSPORT_FAILURE_RE.test(String(result.error?.message ?? ''))
        if (transportFailure) { entry.engineUnavailable = true; reconcile(agent) }
        else if (result && !result.isError && entry.engineUnavailable) { entry.engineUnavailable = false; reconcile(agent) }
      } else if (event === 'agent/disposed') {
        const agent = args[0]?.agent as Agent, entry = entries.get(agent)
        if (entry) {
          entries.delete(agent)
          reconciling = true
          try { for (const name of [...entry.masks.keys()]) release(entry, name) } finally { reconciling = false }
        }
      } else if (event === 'agent/created' || event === 'agent/status' || event === 'agent/inbox/claimed') {
        const agent = args[0]?.agent as Agent | undefined
        if (agent) reconcile(agent)
      } else if (event === 'tools/change') {
        reconcileAll()
      } else if (event === 'session/event') {
        const [session, change] = args
        const type = change?.type
        // Only react to session events that can change sandbox policy or cwd.
        // Discovered packs remain monotonic for the agent lifetime to preserve KV cache.
        if (type === 'sandbox/mode' || type === 'cwd/changed' || type === 'working-directory/changed') {
          const agents = host.get?.('agents') as { list?(): Agent[] } | undefined
          for (const agent of new Set([...(agents?.list?.() ?? []), ...entries.keys()])) {
            if (!session || agent.session === session) reconcile(agent)
          }
        }
      }
    }, { global: true, prepend: true })
    if (typeof off === 'function') listeners.push(off)
    reconcileAll()
  }
  return {
    reconcile,
    status(agent?: Agent): string {
      if (!enabled) return '工具路由：关闭'
      if (!host.on) return '内置工具隐藏：宿主缺少生命周期事件，保留内置工具'
      if (agent) reconcile(agent)
      const entry = agent && entries.get(agent)
      if (!entry) return '内置工具隐藏：等待代理作用域'
      return `内置工具隐藏：${maskedNames().map(name => `${name}: ${entry.reasons.get(name) ?? 'retained'}`).join('；')}`
    },
    dispose() {
      stopped = true
      for (const off of listeners.splice(0)) off()
      for (const entry of entries.values()) for (const name of [...entry.masks.keys()]) release(entry, name)
      entries.clear()
    },
  }
}
