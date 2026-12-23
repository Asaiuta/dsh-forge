/** GUI rollback owns HTTP confirmation. The sidecar owns planning and all writes. */
import path from 'node:path'
import { randomBytes } from 'node:crypto'
import { LedgerApiError } from './ledger-api.ts'
import { canonicalWorkspace } from './fs-paths.ts'
import type { DshSessionScope } from './dsh-identity.ts'
import { SidecarCallError } from './sidecar.ts'
import type { ForgeExec } from '../src-ng/exec.ts'
import { resolveLedgerAuthor } from '../src-ng/ledger-origin.ts'

type LedgerGuard = (exec: ForgeExec, args: Record<string, unknown>, tool: string) => Promise<ForgeExec>
type CallEngine = (request: Record<string, unknown> & { method: string }) => Promise<{ value: Record<string, unknown> }>
export interface LedgerRollbackOptions { guard?: LedgerGuard; now?: () => number; ttlMs?: number }
interface Ticket {
  workspace: string
  rootSessionId: string
  reason: string
  expires: number
  files: string[]
  request: Record<string, unknown> & { method: string }
}

function selectionOf(value: unknown): Record<string, unknown> {
  if (!value || typeof value !== 'object' || Array.isArray(value)) throw new LedgerApiError('selection is required')
  const source = value as Record<string, unknown>
  if (Object.keys(source).some(key => !['batch', 'latest', 'throughBatch', 'node', 'pathContains', 'version'].includes(key))) throw new LedgerApiError('invalid selection field')
  if ([source.batch !== undefined, source.latest === true, source.throughBatch !== undefined].filter(Boolean).length !== 1) throw new LedgerApiError('provide exactly one of batch, latest=true or throughBatch')
  if (source.latest !== undefined && source.latest !== true) throw new LedgerApiError('latest must be true or omitted')
  if (source.batch !== undefined && (!Number.isSafeInteger(source.batch) || Number(source.batch) < 1)) throw new LedgerApiError('batch must be a positive integer')
  if (source.throughBatch !== undefined && (!Number.isSafeInteger(source.throughBatch) || Number(source.throughBatch) < 0)) throw new LedgerApiError('throughBatch must be a nonnegative integer')
  if (source.node !== undefined && (typeof source.node !== 'string' || !/^b\d+:n\d+$/.test(source.node) || source.batch === undefined)) throw new LedgerApiError('node requires a specific batch')
  if (source.pathContains !== undefined && (typeof source.pathContains !== 'string' || !source.pathContains.trim())) throw new LedgerApiError('pathContains must be a nonempty string')
  if (source.version !== undefined && (source.version !== 'before' && source.version !== 'after' || source.batch === undefined || source.node === undefined || source.pathContains !== undefined)) throw new LedgerApiError('version requires explicit batch + node and before|after')
  const { pathContains, ...selection } = source
  return { ...selection, ...(pathContains === undefined ? {} : { path: pathContains }) }
}

/** The host signs only complete plans. Display budgets never change the set of locked files. */
export function createLedgerRollbackService(options: LedgerRollbackOptions, call: CallEngine) {
  const tickets = new Map<string, Ticket>()
  const now = options.now ?? Date.now
  const engine = async (request: Ticket['request']) => {
    try { return (await call(request)).value }
    catch (error) {
      if (error instanceof SidecarCallError) throw new LedgerApiError(error.message, 409)
      throw new LedgerApiError(error instanceof Error ? error.message : String(error), 503)
    }
  }
  return async (body: Record<string, unknown>, scope: DshSessionScope) => {
    if (!options.guard) throw new LedgerApiError('DSH filesystem execution guard is unavailable', 503)
    if (!scope?.sessionId?.trim() || !scope.rootSessionId.trim() || body.sessionId !== scope.sessionId) {
      throw new LedgerApiError('an active, matching DSH session is required')
    }
    if (typeof body.workspace !== 'string' || !path.isAbsolute(body.workspace) || canonicalWorkspace(body.workspace) !== scope.workspace) {
      throw new LedgerApiError('workspace does not match the current session')
    }
    const workspace = scope.workspace
    const reason = typeof body.reason === 'string' ? body.reason.trim() : ''
    if (!reason) throw new LedgerApiError('reason is required')
    if (body.action !== 'preview' && body.action !== 'confirm') throw new LedgerApiError('action must be preview or confirm')
    const fields = ['action', 'workspace', 'sessionId', 'reason', body.action === 'preview' ? 'selection' : 'token']
    if (Object.keys(body).some(key => !fields.includes(key))) throw new LedgerApiError('unknown rollback request field')
    for (const [id, entry] of tickets) if (entry.expires <= now()) tickets.delete(id)
    const guard = options.guard
    const execution = async () => {
      try { return await guard({ agent: scope.agent, cwd: workspace }, {}, 'forge_rollback') }
      catch (error) { throw new LedgerApiError(error instanceof Error ? error.message : String(error), 503) }
    }
    if (body.action === 'preview') {
      const selection = selectionOf(body.selection)
      const exec = await execution()
      if (!exec.authorizeNativePaths) throw new LedgerApiError('DSH path authorization is unavailable', 503)
      const args = { ...selection, root: workspace, rootSessionId: scope.rootSessionId, reason, skipExternal: true }
      const { files, ledgerRevision } = await engine({ ...args, method: 'rollbackTargets' })
      if (!Array.isArray(files) || !files.length || files.some(file => typeof file !== 'string' || !file)
        || typeof ledgerRevision !== 'string' || !ledgerRevision) throw new LedgerApiError('invalid rollback targets', 409)
      const paths = files.map(file => path.resolve(workspace, file))
      await exec.authorizeNativePaths(paths)
      const request = { ...args, method: 'rollback', expectedLedger: ledgerRevision }
      const preview = await engine({ ...request, dryRun: true })
      const { items, planRevision } = preview
      if (preview.status !== 'plan' || preview.dryRun !== true || typeof planRevision !== 'string' || !planRevision
        || !Array.isArray(items) || items.length !== files.length
        || items.some((item, i) => item?.file !== files[i] || !['restore', 'delete', 'skip'].includes(item.action))) {
        throw new LedgerApiError('incomplete rollback plan', 409)
      }
      const writes = paths.filter((_, i) => items[i].action !== 'skip')
      if (!writes.length) throw new LedgerApiError('所选文件已是目标版本，无需回退', 409)
      const token = randomBytes(32).toString('base64url')
      const expires = now() + Math.min(options.ttlMs ?? 120_000, 120_000)
      if (tickets.size >= 256) tickets.delete(tickets.keys().next().value!)
      tickets.set(token, { workspace, rootSessionId: scope.rootSessionId, reason, expires, files: writes,
        request: { ...request, expectedPlan: planRevision, dryRun: false } })
      return { token, expiresAt: new Date(expires).toISOString(), preview }
    }
    if (typeof body.token !== 'string') throw new LedgerApiError('token is required')
    const ticket = tickets.get(body.token)
    tickets.delete(body.token)
    if (!ticket || ticket.workspace !== workspace || ticket.rootSessionId !== scope.rootSessionId || ticket.reason !== reason) {
      throw new LedgerApiError('token expired, consumed, or mismatched', 409)
    }
    const exec = await execution()
    if (!exec.withNativeWrite) throw new LedgerApiError('DSH mutation fence is unavailable', 503)
    try {
      const result = await exec.withNativeWrite(ticket.files, () => {
        if (ticket.expires <= now()) throw new LedgerApiError('rollback preview expired', 409)
        const author = resolveLedgerAuthor(exec, undefined)
        if (author.dsh?.rootSessionId !== ticket.rootSessionId) throw new LedgerApiError('session changed since preview', 409)
        return engine({ ...ticket.request, ...author })
      })
      if (result.status !== 'applied' || result.dryRun !== false || !Number.isSafeInteger(result.newBatch)) {
        throw new LedgerApiError('rollback outcome unknown, refresh the ledger before retrying', 503)
      }
      return { result }
    } catch (error) {
      if (error instanceof LedgerApiError) throw error
      throw new LedgerApiError(error instanceof Error ? error.message : String(error), 409)
    }
  }
}
