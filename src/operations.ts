/** Optional at-most-once tool requests. Unknown outcomes never authorize retries. */
import { createHash } from 'node:crypto'
import { existsSync, mkdirSync, readFileSync, openSync, writeFileSync, fsyncSync, closeSync, readdirSync } from 'node:fs'
import path from 'node:path'
import { withFileLock, workdirOf, type ForgeExec } from './write-gates.ts'
import { atomicWrite, readLedgerTail, storeFor, hasPendingTransaction } from './ledger.ts'
import { canonicalWorkspace } from './fs-paths.ts'
import { operationContext } from './operation-context.ts'
import { outputPreview, jsonBytes, OUTPUT_PAGE_BYTES } from './output-budget.ts'
import { archiveOutputReceipt } from './output-receipts.ts'
import { dshAgentIdentity } from './dsh-identity.ts'

interface OperationRecord {
  version: 1; id: string; digest: string; actor: string; rootSessionId?: string; agentName?: string; parentAgentName?: string; tool: string
  startedAt: number; finishedAt?: number; result?: unknown; error?: string
  cancelRequestedAt?: number
}
export interface OperationReceipt {
  id: string; tool: string; state: 'running' | 'completed' | 'rejected' | 'committed' | 'unknown'
  startedAt: number; finishedAt?: number; batches: number[]; replayed?: boolean; note?: string
}
const active = new Map<string, { controller: AbortController; record: OperationRecord }>()
const hash = (value: string) => createHash('sha256').update(value).digest('hex')
const OPERATION_ID_RE = /^[A-Za-z0-9][A-Za-z0-9_.:-]{0,79}$/
function stable(value: unknown): unknown {
  if (Array.isArray(value)) return value.map(stable)
  if (value && typeof value === 'object') return Object.fromEntries(Object.entries(value).filter(([, v]) => v !== undefined).sort(([a], [b]) => a.localeCompare(b)).map(([k, v]) => [k, stable(v)]))
  return value
}
function coordinate(id: unknown, exec?: ForgeExec, requestedWorkspace?: unknown) {
  if (typeof id !== 'string' || !OPERATION_ID_RE.test(id)) throw new Error('operationId must be 1–80 ASCII letters, digits, _, ., : or -')
  const workspace = canonicalWorkspace(typeof requestedWorkspace === 'string' ? requestedWorkspace : workdirOf(exec))
  const actor = exec?.agent?.session?.header?.id
  if (!actor) throw new Error('operationId requires an identified host session')
  const store = storeFor(workspace)
  const file = path.join(store.dir, 'operations', hash(id) + '.json')
  return { id, actor, workspace, store, file }
}
function validateRecord(raw: unknown, id: string, actor: string): OperationRecord {
  if (!raw || typeof raw !== 'object' || Array.isArray(raw)) throw new Error('operation is corrupt or belongs to another session')
  const record = raw as OperationRecord
  if (record.version !== 1 || record.id !== id || record.actor !== actor || !/^[a-f0-9]{64}$/.test(record.digest)
    || record.rootSessionId !== undefined && (typeof record.rootSessionId !== 'string' || !record.rootSessionId.trim())) throw new Error('operation is corrupt or belongs to another session')
  return record
}
function load(file: string, id: string, actor: string): OperationRecord {
  return validateRecord(JSON.parse(readFileSync(file, 'utf8')), id, actor)
}
function operationKey(id: string, digest: string): string { return `${id}\0${digest}` }
function receipt(
  record: OperationRecord,
  context: ReturnType<typeof coordinate>,
  batchesByOperation?: ReadonlyMap<string, number[]>,
  pendingTransaction?: boolean,
): OperationReceipt {
  const batches = batchesByOperation
    ? [...(batchesByOperation.get(operationKey(record.id, record.digest)) ?? [])]
    : readLedgerTail(context.store, Number.MAX_SAFE_INTEGER)
      .filter(b => b.operation?.id === record.id && b.operation.digest === record.digest && b.kind !== 'external').map(b => b.id)
  const result = record.result as Record<string, unknown> | undefined
  const hasPending = pendingTransaction ?? hasPendingTransaction(context.store)
  const state = batches.length ? 'committed' : hasPending ? 'unknown' : record.finishedAt !== undefined
    ? result?.error || result?.ok === false ? 'rejected' : 'completed'
    : active.has(context.file) ? 'running' : 'unknown'
  return { id: record.id, tool: record.tool, state, startedAt: record.startedAt, ...(record.finishedAt === undefined ? {} : { finishedAt: record.finishedAt }), batches,
    ...(record.error ? { note: outputPreview(record.error) } : {}),
    ...(state === 'unknown' ? { note: 'Interrupted without a definitive receipt. Inspect history/state; do not retry with a new operationId automatically.' } : {}) }
}
export function queryOperation(id: unknown, exec?: ForgeExec, workspace?: unknown): OperationReceipt {
  const context = coordinate(id, exec, workspace)
  if (!existsSync(context.file)) throw new Error('operationId was not recorded in this workspace')
  return receipt(load(context.file, context.id, context.actor), context)
}
/** Private UI projection: human workspace access does not impersonate a model session. */
function belongsToRoot(record: OperationRecord, rootSessionId: string): boolean {
  return (record.rootSessionId ?? record.actor) === rootSessionId
}
function panelRecord(workspace: string, id: unknown, rootSessionId: string) {
  const context = coordinate(id, { agent: { session: { header: { id: 'forge-operations-http', cwd: workspace } } } }, workspace)
  const stored = JSON.parse(readFileSync(context.file, 'utf8')) as OperationRecord
  const record = validateRecord(stored, context.id, stored.actor)
  if (!belongsToRoot(record, rootSessionId)) throw new Error('operation not found in this session')
  return { context, record }
}
function panelSummary(
  context: ReturnType<typeof coordinate>,
  record: OperationRecord,
  batchesByOperation?: ReadonlyMap<string, number[]>,
  pendingTransaction?: boolean,
) {
  return { ...receipt(record, context, batchesByOperation, pendingTransaction), actor: record.actor,
    ...(record.agentName ? { agentName: record.agentName } : {}),
    ...(record.parentAgentName ? { parentAgentName: record.parentAgentName } : {}),
    active: active.has(context.file),
    cancellable: active.has(context.file) && !active.get(context.file)!.controller.signal.aborted && record.finishedAt === undefined,
    cancelRequestedAt: record.cancelRequestedAt }
}
export function listOperationRecords(workspace: string, rootSessionId: string, cursor?: string, limit = 25) {
  if (!rootSessionId.trim()) throw new Error('session scope is required')
  if (!Number.isSafeInteger(limit) || limit < 1 || limit > 100) throw new Error('limit must be 1–100')
  const root = canonicalWorkspace(workspace)
  const store = storeFor(root)
  const directory = path.join(store.dir, 'operations')
  const entries = existsSync(directory)
    ? readdirSync(directory, { withFileTypes: true }).filter(e => e.isFile() && /^[a-f0-9]{64}\.json$/.test(e.name))
    : []
  const records: ReturnType<typeof panelSummary>[] = []
  if (entries.length > 0) {
    const batchesByOperation = new Map<string, number[]>()
    for (const batch of readLedgerTail(store, Number.MAX_SAFE_INTEGER)) {
      if (batch.kind === 'external' || !batch.operation) continue
      const key = operationKey(batch.operation.id, batch.operation.digest)
      const list = batchesByOperation.get(key)
      if (list) list.push(batch.id)
      else batchesByOperation.set(key, [batch.id])
    }
    const pendingTransaction = hasPendingTransaction(store)
    for (const entry of entries) {
      const file = path.join(directory, entry.name)
      try {
        const raw = JSON.parse(readFileSync(file, 'utf8')) as Partial<OperationRecord>
        if (typeof raw?.id !== 'string' || !OPERATION_ID_RE.test(raw.id) || typeof raw.actor !== 'string' || !raw.actor) continue
        if (`${hash(raw.id)}.json` !== entry.name) continue
        const record = validateRecord(raw, raw.id, raw.actor)
        if (!belongsToRoot(record, rootSessionId)) continue
        records.push(panelSummary({ id: record.id, actor: record.actor, workspace: root, store, file }, record, batchesByOperation, pendingTransaction))
      } catch {
        // Skip corrupt or partially written operation files instead of failing the whole list.
        continue
      }
    }
    records.sort((a, b) => b.startedAt - a.startedAt || a.id.localeCompare(b.id))
  }
  const snapshot = hash(JSON.stringify([root, rootSessionId, records]))
  let offset = 0
  if (cursor) {
    const page = JSON.parse(Buffer.from(cursor, 'base64url').toString('utf8'))
    if (page.snapshot !== snapshot || !Number.isSafeInteger(page.offset) || page.offset < 0 || page.offset > records.length) throw new Error('operation snapshot changed; refresh the list')
    offset = page.offset
  }
  const end = Math.min(offset + limit, records.length)
  return { items: records.slice(offset, end), total: records.length, snapshot,
    ...(end < records.length ? { nextCursor: Buffer.from(JSON.stringify({ snapshot, offset: end })).toString('base64url') } : {}) }
}
export function inspectOperation(workspace: string, id: unknown, rootSessionId: string, offset = 0, snapshot?: string) {
  if (!rootSessionId.trim()) throw new Error('session scope is required')
  const { context, record } = panelRecord(workspace, id, rootSessionId)
  const text = JSON.stringify(record.result ?? { error: record.error ?? null }, null, 2)
  const current = hash(JSON.stringify([record.id, record.digest, text]))
  if ((offset > 0 || snapshot !== undefined) && snapshot !== current) throw new Error('receipt snapshot changed; reload the receipt')
  if (!Number.isSafeInteger(offset) || offset < 0 || offset > text.length) throw new Error('invalid receipt offset')
  let end = Math.min(offset + 8192, text.length)
  if (end < text.length && /[\uD800-\uDBFF]/.test(text[end - 1])) end--
  return { operation: panelSummary(context, record), digest: record.digest,
    receipt: { snapshot: current, text: text.slice(offset, end), offset, total: text.length, complete: end === text.length, ...(end < text.length ? { nextOffset: end } : {}) } }
}
export function cancelOperation(workspace: string, id: unknown, rootSessionId: string) {
  const { context, record } = panelRecord(workspace, id, rootSessionId), pending = active.get(context.file)
  if (!pending || record.finishedAt !== undefined) throw new Error('该操作已结束或当前宿主无法取消，请刷新记录')
  if (!pending.controller.signal.aborted) {
    pending.record.cancelRequestedAt = Date.now()
    atomicWrite(context.file, JSON.stringify(pending.record))
    pending.controller.abort(new Error('操作已由管理界面请求取消；请核对最终状态'))
  }
  return panelSummary(context, pending.record)
}
export async function runOperation(id: unknown, tool: string, args: Record<string, unknown>, exec: ForgeExec | undefined, execute: (exec?: ForgeExec) => Promise<unknown>) {
  const context = coordinate(id, exec)
  const digest = hash(JSON.stringify(stable({ tool, args, actor: context.actor, workspace: context.workspace })))
  return withFileLock(context.file, async () => {
    if (existsSync(context.file)) {
      const record = load(context.file, context.id, context.actor)
      if (record.digest !== digest) throw new Error('operationId already belongs to a different request; never reuse it for changed arguments')
      const operation = { ...receipt(record, context), replayed: true }
      if (record.finishedAt === undefined) throw new Error(`operation ${context.id} is ${operation.state}; query forge_history operationId before deciding how to continue`)
      return { value: record.result, operation }
    }
    exec?.signal?.throwIfAborted()
    mkdirSync(path.dirname(context.file), { recursive: true })
    const identity = dshAgentIdentity(exec?.agent)
    const record: OperationRecord = { version: 1, id: context.id, actor: context.actor,
      rootSessionId: identity?.rootSessionId ?? context.actor,
      ...(identity ? { agentName: identity.agentName, ...(identity.parentAgentName ? { parentAgentName: identity.parentAgentName } : {}) } : {}),
      digest, tool, startedAt: Date.now() }
    // Exclusive creation also fences other host processes. Never erase a pending intent.
    const fd = openSync(context.file, 'wx')
    try { writeFileSync(fd, JSON.stringify(record)); fsyncSync(fd) } finally { closeSync(fd) }
    const controller = new AbortController()
    const signal = exec?.signal ? AbortSignal.any([exec.signal, controller.signal]) : controller.signal
    active.set(context.file, { controller, record })
    try {
      const value = await operationContext.run({ id: context.id, digest, workspace: context.workspace }, () => execute({ ...exec, signal }))
      record.result = value; record.finishedAt = Date.now()
      atomicWrite(context.file, JSON.stringify(record))
      return { value, operation: receipt(record, context) }
    } catch (error) {
      // A throw can happen after a commit. Keep the intent unresolved, never label it safe to retry.
      delete record.finishedAt; delete record.result
      record.error = error instanceof Error ? error.message : String(error)
      try { atomicWrite(context.file, JSON.stringify(record)) } catch { /* original durable intent remains */ }
      throw error
    } finally { active.delete(context.file) }
  })
}

export const OPERATION_SCHEMA = { type: 'object', additionalProperties: false, properties: {
  id: { type: 'string', required: true }, tool: { type: 'string', required: true }, state: { type: 'string', required: true },
  startedAt: { type: 'number', required: true }, finishedAt: { type: 'number' },
  batches: { type: 'array', required: true, items: { type: 'integer' } }, replayed: { type: 'boolean' }, note: { type: 'string' },
} } as const
interface ToolShape {
  name: string; parameters: object; output: { schema: object; render(args: never, value: never): Array<{ type: 'text'; text: string }> }
  execute(args: Record<string, unknown>, exec?: ForgeExec): Promise<unknown>
}
/** Shared additive boundary; no extra call or receipt overhead when the option is omitted. */
export function operationTool<T extends ToolShape>(definition: T, mutating: (args: Record<string, unknown>) => boolean) {
  const bound = (value: Record<string, unknown>, exec?: ForgeExec) => {
    if (jsonBytes(value) <= OUTPUT_PAGE_BYTES) return value
    const operationReceiptRef = archiveOutputReceipt(storeFor(canonicalWorkspace(workdirOf(exec))), { version: 1, kind: 'tool-receipt', tool: definition.name, value })
    const result: Record<string, unknown> = { operationReceiptRef, receiptComplete: false,
      note: 'Receipt abbreviated; forge_history detail=receipt receiptRef=operationReceiptRef retrieves the complete frozen result.' }
    for (const key of ['status', 'ok', 'action', 'batch', 'newBatch', 'revertedBatch', 'ticket', 'dryRun', 'operation']) if (value[key] !== undefined) result[key] = value[key]
    if (typeof value.error === 'string') result.error = outputPreview(value.error) + `; full receipt ${operationReceiptRef}`
    const properties = (definition.output.schema as { properties?: Record<string, { required?: boolean; type?: string }> }).properties ?? {}
    for (const [key, spec] of Object.entries(properties)) if (spec.required && !(key in result)) result[key] = spec.type === 'array' ? [] : spec.type === 'object' ? {} : value[key]
    if (jsonBytes(result) > OUTPUT_PAGE_BYTES) throw new Error(`receipt metadata exceeds budget; complete receipt ${operationReceiptRef}`)
    return result
  }
  const execute = async (args: Record<string, unknown>, exec?: ForgeExec) => {
    const { operationId, ...input } = args
    const call = async (execution = exec) => {
      const value = await definition.execute(input, execution) as Record<string, unknown>
      return value
    }
    if (operationId === undefined) return bound(await call(), exec)
    if (!mutating(input)) throw new Error('operationId is only supported for mutations; query it through forge_history')
    const { value, operation } = await runOperation(operationId, definition.name, input, exec, call)
    return bound({ ...(value as Record<string, unknown>), operation }, exec)
  }
  return { ...definition, parameters: { ...definition.parameters,
    operationId: { type: 'string' as const, description: 'Optional retry key for this mutation (1–80 ASCII characters). Reuse with identical arguments; query forge_history operationId if interrupted.' },
  }, output: { ...definition.output, schema: { ...definition.output.schema,
    properties: { ...(definition.output.schema as { properties?: object }).properties, operation: OPERATION_SCHEMA,
      operationReceiptRef: { type: 'string' as const }, receiptComplete: { type: 'boolean' as const }, note: { type: 'string' as const },
    },
  }, render: (args: unknown, value: Record<string, unknown>) => {
    if (value.operationReceiptRef) return [{ type: 'text' as const, text: JSON.stringify(value) }]
    const content = definition.output.render(args as never, value as never)
    const op = value.operation as OperationReceipt | undefined
    return op ? [...content, { type: 'text' as const, text: `operation ${op.id}: ${op.state}${op.replayed ? ' (replayed)' : ''}` }] : content
  } }, execute: execute as T['execute'] }
}
