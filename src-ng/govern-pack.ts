/**
 * Governance pack: four full-schema tools mounted CONDITIONALLY via the host's
 * `tools.register(definition, { when })` step-time activation contract — the
 * same mechanism the host provides for discoverable pools (host
 * dsh-tools: register stores `when`, `resolve()` admits the schema only when
 * the predicate holds, so a selection made mid-session is visible on the next
 * model step).
 *
 * The resident `forge_govern` stub selects the pack; once selected, the four
 * real schemas shadow the stub's flat action enum. Execute guards re-check the
 * selection so a stale schema cannot act after the pack is revoked.
 *
 * @module dsh-forge-ng/govern-pack
 */
import type { ParameterSchemaSpec } from '@deepseek-ai/dsh-tools'
import { workdirOf, type ForgeExec } from './exec.ts'
import { Sidecar, SidecarCallError } from './sidecar.ts'
import { runRequest } from './requests.ts'
import { defineForgeTool } from './host.ts'
import type { createExecutionGuard } from './execution.ts'

/** The agent keys whose next step admits the pack. Keyed by session header id. */
const selected = new Set<string>()

export function sessionKeyOf(agent: NonNullable<ForgeExec['agent']> | undefined): string {
  return agent?.id ?? agent?.session?.header?.id ?? 'default'
}

export function selectGovernPack(agent: NonNullable<ForgeExec['agent']> | undefined): void {
  selected.add(sessionKeyOf(agent))
}

export function disposeGovernPack(): void {
  selected.clear()
}

/** The step-time activation predicate handed to tools.register. */
function whenAdmitted(activation: { agent?: NonNullable<ForgeExec['agent']> }): boolean {
  try {
    return selected.has(sessionKeyOf(activation?.agent))
  } catch {
    return false // a throwing predicate breaks the host's admission; fail closed
  }
}

function forwarder(sidecar: Sidecar, method: string) {
  return async (args: Record<string, unknown>, exec: ForgeExec | undefined) => {
    const session = sessionKeyOf(exec?.agent)
    if (!selected.has(session)) return { status: 'error', error: 'governance pack is not admitted for this scope; call forge_govern action=discover first' }
    try {
      const { rendered, value } = await runRequest(sidecar, { method, root: workdirOf(exec), ...args }, exec)
      return { ...value, rendered }
    } catch (error) {
      return { status: 'error', error: error instanceof SidecarCallError ? error.message : String(error) }
    }
  }
}

const GOVERN_SCHEMA = {
  type: 'object',
  additionalProperties: true,
  properties: {
    status: { type: 'string' },
    action: { type: 'string' },
    payload: { type: 'object', additionalProperties: true },
    error: { type: 'string' },
  },
} as const

/** Rendered travels in the value on this path (one-off shapes; see discovery.ts). */
function render(_args: unknown, value: { rendered?: string }) {
  return [{ type: 'text' as const, text: value.rendered ?? JSON.stringify(value) }]
}

const HISTORY_PARAMETERS: ParameterSchemaSpec = {
  batch: { type: 'integer', description: 'Return this ledger batch with its snapshot diff hunks.' },
  pathContains: { type: 'string', description: 'List batches touching paths containing this substring.' },
  keyword: { type: 'string', description: 'List batches whose reason matches this keyword.' },
  limit: { type: 'integer', description: 'Max batches listed (newest first); default 20.' },
}

const ROLLBACK_PARAMETERS: ParameterSchemaSpec = {
  batch: { type: 'integer', description: 'Restore this recorded batch (three alternatives: batch / latest / throughBatch).' },
  latest: { type: 'boolean', description: 'Restore the latest batch.' },
  throughBatch: { type: 'integer', description: 'Restore batches up to this number.' },
  dryRun: { type: 'boolean', description: 'Default true: plan only. Pass false to write.' },
  path: { type: 'string', description: 'Restrict the restore to paths under this root.' },
  revision: { type: 'string', description: 'Optional CAS: refuse when current bytes do not match.' },
}

const TRACE_PARAMETERS: ParameterSchemaSpec = {
  files: { type: 'array', required: true, items: { type: 'string' }, description: 'Files to analyze (absolute or workspace-relative).' },
  view: { type: 'string', enum: ['dependencies'], description: 'Default dependencies: static import/require edges resolved to workspace files.' },
}

const PROJECT_PARAMETERS: ParameterSchemaSpec = {
  action: { type: 'string', required: true, enum: ['create', 'task', 'list', 'get'], description: 'create: new private project; task: add task; list/get: query.' },
  project: { type: 'string', description: 'Project id (task/get).' },
  title: { type: 'string', description: 'create/task title.' },
}

export interface PackHost {
  tools: {
    register(definition: unknown, options?: { when?: (activation: unknown) => boolean | Promise<boolean> }): (() => void) | void
    view?(agent?: unknown): { registrations?: Map<string, unknown> } | undefined
  }
  logger?: { warn(message: string): void }
}

/**
 * Register the four conditional tools. Returns the disposer that unregisters
 * them and clears selection; `false` when the host rejected a conditional
 * registration (old SDK) — the caller then keeps stub-only forwarding.
 */
export function mountGovernPack(host: PackHost, sidecar: Sidecar, guard?: ReturnType<typeof createExecutionGuard>): boolean | (() => void) {
  const view = host.tools.view?.()
  if (view && !view.registrations) {
    host.logger?.warn('dsh-forge-ng: this SDK has no conditional registration; using forge_govern forwarding')
    return false
  }
  const disposers: Array<(() => void) | void> = []
  const packs: Array<{ name: string; description: string; parameters: ParameterSchemaSpec; method: string }> = [
    { name: 'forge_history', method: 'history',
      description: 'Ledger query: batches with reasons, files and snapshot diffs; batch=N returns one batch with hunks.',
      parameters: HISTORY_PARAMETERS },
    { name: 'forge_rollback', method: 'rollback',
      description: 'Restore recorded ledger batches. dryRun defaults true — pass false to write. Refuses on revision mismatch.',
      parameters: ROLLBACK_PARAMETERS },
    { name: 'forge_trace', method: 'trace',
      description: 'Static dependency view over workspace files (imports/requires resolved to files).',
      parameters: TRACE_PARAMETERS },
    { name: 'forge_project', method: 'project',
      description: 'Private projects and tasks: create, task, list, get.',
      parameters: PROJECT_PARAMETERS },
  ]
  try {
    for (const pack of packs) {
      disposers.push(host.tools.register(defineForgeTool({
        name: pack.name,
        description: pack.description,
        parameters: pack.parameters,
        output: { schema: GOVERN_SCHEMA, render },
        isConcurrencySafe: () => false,
        execute: forwarder(sidecar, pack.method),
      }, guard), { when: whenAdmitted as unknown as ((activation: unknown) => boolean) }))
    }
  } catch (error) {
    for (const d of disposers) { try { d?.() } catch { /* best effort */ } }
    host.logger?.warn(`dsh-forge-ng: conditional registration unavailable (${error instanceof Error ? error.message : String(error)}); forge_govern stub stays the only governance surface`)
    return false
  }
  return () => {
    disposeGovernPack()
    for (const d of disposers) { try { d?.() } catch { /* already disposed */ } }
  }
}
