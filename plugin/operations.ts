/** Read historical operation receipts. The retired TS writer owns no live requests. */
import { createHash } from 'node:crypto'
import { existsSync, readFileSync, readdirSync } from 'node:fs'
import path from 'node:path'
import { readLedgerTail, storeFor, hasPendingTransaction, type StorePaths } from './ledger.ts'
import { canonicalWorkspace } from './fs-paths.ts'
import { outputPreview } from './output-budget.ts'

interface OperationRecord {
  version: 1; id: string; digest: string; actor: string; rootSessionId?: string; agentName?: string; parentAgentName?: string; tool: string
  startedAt: number; finishedAt?: number; result?: unknown; error?: string
  cancelRequestedAt?: number
}
interface OperationReceipt {
  id: string; tool: string; state: 'completed' | 'rejected' | 'committed' | 'unknown'
  startedAt: number; finishedAt?: number; batches: number[]; note?: string
}
const hash = (value: string) => createHash('sha256').update(value).digest('hex')
const OPERATION_ID_RE = /^[A-Za-z0-9][A-Za-z0-9_.:-]{0,79}$/

function validateRecord(raw: unknown, id: string): OperationRecord {
  const record = raw as OperationRecord
  if (!record || record.version !== 1 || record.id !== id || typeof record.actor !== 'string' || !record.actor
    || !/^[a-f0-9]{64}$/.test(record.digest)
    || record.rootSessionId !== undefined && (typeof record.rootSessionId !== 'string' || !record.rootSessionId.trim())) {
    throw new Error('operation is corrupt or belongs to another session')
  }
  return record
}
function operationKey(id: string, digest: string): string { return `${id}\0${digest}` }
function receipt(
  record: OperationRecord,
  store: StorePaths,
  batchesByOperation?: ReadonlyMap<string, number[]>,
  pendingTransaction?: boolean,
): OperationReceipt {
  const batches = batchesByOperation
    ? [...(batchesByOperation.get(operationKey(record.id, record.digest)) ?? [])]
    : readLedgerTail(store, Number.MAX_SAFE_INTEGER)
      .filter(b => b.operation?.id === record.id && b.operation.digest === record.digest && b.kind !== 'external').map(b => b.id)
  const result = record.result as Record<string, unknown> | undefined
  const hasPending = pendingTransaction ?? hasPendingTransaction(store)
  const state = batches.length ? 'committed' : hasPending ? 'unknown' : record.finishedAt !== undefined
    ? result?.error || result?.ok === false ? 'rejected' : 'completed'
    : 'unknown'
  return { id: record.id, tool: record.tool, state, startedAt: record.startedAt, ...(record.finishedAt === undefined ? {} : { finishedAt: record.finishedAt }), batches,
    ...(record.error ? { note: outputPreview(record.error) } : {}),
    ...(state === 'unknown' ? { note: 'Interrupted without a definitive receipt. Inspect history/state; do not retry with a new operationId automatically.' } : {}) }
}
/** Private UI projection: human workspace access does not impersonate a model session. */
function belongsToRoot(record: OperationRecord, rootSessionId: string): boolean {
  return (record.rootSessionId ?? record.actor) === rootSessionId
}
function panelRecord(workspace: string, id: unknown, rootSessionId: string) {
  if (!rootSessionId.trim()) throw new Error('session scope is required')
  if (typeof id !== 'string' || !OPERATION_ID_RE.test(id)) throw new Error('operationId must be 1–80 ASCII letters, digits, _, ., : or -')
  const store = storeFor(canonicalWorkspace(workspace))
  const file = path.join(store.dir, 'operations', hash(id) + '.json')
  const record = validateRecord(JSON.parse(readFileSync(file, 'utf8')), id)
  if (!belongsToRoot(record, rootSessionId)) throw new Error('operation not found in this session')
  return { store, record }
}
function panelSummary(
  store: StorePaths,
  record: OperationRecord,
  batchesByOperation?: ReadonlyMap<string, number[]>,
  pendingTransaction?: boolean,
) {
  return { ...receipt(record, store, batchesByOperation, pendingTransaction), actor: record.actor,
    ...(record.agentName ? { agentName: record.agentName } : {}),
    ...(record.parentAgentName ? { parentAgentName: record.parentAgentName } : {}),
    active: false,
    cancellable: false,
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
        if (typeof raw?.id !== 'string' || !OPERATION_ID_RE.test(raw.id)) continue
        if (`${hash(raw.id)}.json` !== entry.name) continue
        const record = validateRecord(raw, raw.id)
        if (!belongsToRoot(record, rootSessionId)) continue
        records.push(panelSummary(store, record, batchesByOperation, pendingTransaction))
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
  const { store, record } = panelRecord(workspace, id, rootSessionId)
  const text = JSON.stringify(record.result ?? { error: record.error ?? null }, null, 2)
  const current = hash(JSON.stringify([record.id, record.digest, text]))
  if ((offset > 0 || snapshot !== undefined) && snapshot !== current) throw new Error('receipt snapshot changed; reload the receipt')
  if (!Number.isSafeInteger(offset) || offset < 0 || offset > text.length) throw new Error('invalid receipt offset')
  let end = Math.min(offset + 8192, text.length)
  if (end < text.length && /[\uD800-\uDBFF]/.test(text[end - 1])) end--
  return { operation: panelSummary(store, record), digest: record.digest,
    receipt: { snapshot: current, text: text.slice(offset, end), offset, total: text.length, complete: end === text.length, ...(end < text.length ? { nextOffset: end } : {}) } }
}
/** Older clients can still request cancellation; archived receipts are immutable. */
export function cancelOperation(workspace: string, id: unknown, rootSessionId: string): never {
  panelRecord(workspace, id, rootSessionId)
  throw new Error('该操作已结束或当前宿主无法取消，请刷新记录')
}
