/** Reversible, per-agent masks over inherited file and shell tools. Public SDK APIs only. */
import path from 'node:path'
import { canonicalTarget } from './fs-paths.ts'
import { workdirOf, type ForgeExec } from './exec.ts'
import type { NgConfig } from './config.ts'
import type { ForgeFileSystem, ForgePolicyService } from './execution.ts'

type Agent = NonNullable<ForgeExec['agent']>
type Definition = { parameters?: { properties?: Record<string, unknown> } }
type ScopedView = { visible: Map<string, Definition>; restrictable: Set<string> }
interface Registry {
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
const replacements = { edit: 'forge_edit', write: 'forge_file', read: 'forge_read', glob: 'forge_search', grep: 'forge_search', pwsh: 'forge_bash' } as const
type Name = keyof typeof replacements
interface Mask { lift: () => void }
interface Entry { masks: Map<Name, Mask>; reasons: Map<Name, string>; engineUnavailable?: boolean }

/** Diagnostics share masking readiness; never create an index or write files. */
function providerReason(agent: Agent, mutates: boolean): string | undefined {
  if (!agent.ctx) return 'agent services unavailable'
  const fs = agent.ctx.get('fs') as ForgeFileSystem | undefined
  if (!fs || !['resolve', 'processPath', 'processPathFromHostPath', 'stat'].every(key => typeof fs[key as keyof ForgeFileSystem] === 'function')) return 'shared-local filesystem unavailable'
  const cwd = path.resolve(workdirOf({ agent }))
  const mapped = fs.processPathFromHostPath(cwd)
  if (!mapped || canonicalTarget(path.resolve(mapped)) !== canonicalTarget(cwd)) return 'filesystem is not shared-local'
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
  const maskedNames = (): Name[] => config.hideBuiltinTools ? Object.keys(replacements) as Name[] : ['pwsh']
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
    const entry = entries.get(agent) ?? { masks: new Map<Name, Mask>(), reasons: new Map<Name, string>() }
    entries.set(agent, entry)
    try {
      const scoped = agent.ctx.get('tools') as Registry | undefined
      const common = new Map<Name, string | undefined>()
      for (const name of Object.keys(replacements) as Name[]) {
        // Bash applies its own subprocess sandbox policy; file-provider and
        // sidecar fallback rules do not control shell visibility.
        if (name === 'pwsh') continue
        try { common.set(name, providerReason(agent, name === 'edit' || name === 'write')) } catch { common.set(name, 'filesystem readiness unavailable') }
      }
      for (const name of maskedNames()) {
        let reason = name !== 'pwsh' && entry.engineUnavailable ? 'Forge engine unavailable; fallback retained' : common.get(name)
        try {
          const view = scopedView(host.tools, agent)
          const replacement = replacements[name]
          if (!view || !scoped?.restrict) reason = 'scoped restriction API unavailable'
          else if (!owned.has(replacement) || view.visible.get(replacement) !== owned.get(replacement)) reason = `${replacement} unavailable or conditional`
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
        if (exec.name === 'forge_discover') {
          if (result && !result.isError) reconcile(agent)
          return
        }
        const transportFailure = result?.isError && /forge-core.*(?:binary missing|exited|timed out|startup|disposed|invalid response)/i.test(String(result.error?.message ?? ''))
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
      } else if (event === 'tools/change' || event === 'session/event') reconcileAll()
    }, { global: true, prepend: true })
    if (typeof off === 'function') listeners.push(off)
    reconcileAll()
  }
  return {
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
