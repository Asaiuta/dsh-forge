/** Versioned, result-time coordinates for compaction. Never contains source bodies. */
type Scalar = string | number | boolean | null
export type EvidenceValue = Scalar | EvidenceValue[] | { [key: string]: EvidenceValue }
const record = (value: unknown): Record<string, unknown> =>
  value !== null && typeof value === 'object' && !Array.isArray(value) ? value as Record<string, unknown> : {}
const scalar = (value: unknown): value is Scalar => value === null || typeof value === 'string'
  || typeof value === 'boolean' || typeof value === 'number' && Number.isFinite(value)
function pick(value: unknown, keys: readonly string[]): Record<string, EvidenceValue> {
  const source = record(value)
  return Object.fromEntries(keys.filter(key => scalar(source[key])).map(key => [key, source[key] as Scalar]))
}
const IDENTITIES = ['id', 'revision', 'owner', 'status', 'teamTaskId', 'batch', 'batchId', 'node', 'file', 'path', 'workspace',
  'recorded', 'effective', 'applicable', 'persisted', 'provenance']
function identity(value: unknown): Record<string, EvidenceValue> {
  const result = pick(value, IDENTITIES), coordination = record(value).coordination
  if (coordination) result.coordination = pick(coordination, ['revision', 'owner', 'evidence'])
  return result
}

export function compactionEvidence(tool: string, args: Record<string, unknown>, value: unknown, workspace: string): Record<string, EvidenceValue> | undefined {
  const canonical = tool.replace(/^forge_/, 'ff_')
  const editing = ['ff_edit', 'ff_edit_lines', 'ff_edit_symbol'].includes(canonical)
  if (!editing && !['ff_edit_choice', 'ff_replace', 'ff_file', 'ff_history', 'ff_rollback', 'ff_trace'].includes(canonical)) return
  const source = record(value)
  if (source.error || source.ok === false) return
  const action = typeof args.action === 'string' ? args.action
    : editing ? 'edit' : canonical === 'ff_replace' ? 'replace' : tool
  const request = pick(args, ['action', 'path', 'destination', 'teamTaskId', 'operationId', 'snapshotId',
    'ticket', 'choice', 'batch', 'node', 'detail', 'receiptRef', 'sourceSymbol', 'symbol', 'operation'])
  if (editing && Array.isArray(args.files)) request.files = args.files.map(file => pick(file, ['path', 'revision']))
  const result = pick(source, ['status', 'ok', 'batch', 'newBatch', 'revertedBatch', 'hash', 'applied', 'skipped',
    'dryRun', 'receiptComplete', 'receiptRef', 'operationReceiptRef', 'ticket', 'snapshotId', 'resultId', 'resultComplete'])
  for (const key of ['operation', 'taskContext', 'verification', 'archived', 'check', 'audit', 'beforeEvidence', 'evaluation', 'snapshot', 'capture']) {
    if (!source[key]) continue
    result[key] = { ...identity(source[key]), ...pick(source[key], ['state', 'reason', 'snapshotId', 'verified',
      'resultId', 'resultComplete', 'exitCode', 'returned', 'replayed', 'strength', 'complete', 'stale']) }
    const archived = record(source[key]).verification
    if (archived) (result[key] as Record<string, EvidenceValue>).verification = identity(archived)
    const checks = record(source[key]).checks
    if (Array.isArray(checks)) (result[key] as Record<string, EvidenceValue>).checks = checks.map(identity)
    const batches = record(source[key]).batches
    if (Array.isArray(batches)) (result[key] as Record<string, EvidenceValue>).batches = batches.filter(scalar)
  }
  if (Array.isArray(source.files)) result.files = source.files.map(item => typeof item === 'string' ? item : identity(item))
  if (Array.isArray(source.items)) result.items = source.items.map(item => {
    const row = identity(item), checks = record(item).checks
    if (Array.isArray(checks)) row.checks = checks.map(identity)
    return row
  })
  const payload = record(source.payload)
  if (Object.keys(payload).length) {
    const projected = pick(payload, ['teamTaskId', 'receiptComplete', 'available'])
    result.payload = projected
  }
  // Cursors are ephemeral. Keep completion and stable snapshot coordinates;
  // callers restart the original query after expiry rather than replaying a cursor.
  for (const key of ['page', 'diff', 'read']) {
    if (source[key]) result[key] = pick(source[key], ['complete', 'snapshot', 'snapshotId', 'total', 'returned'])
  }
  if (Object.keys(payload).length) result.payloadPage = pick(payload, ['complete', 'total', 'returned'])
  const batch = source.newBatch ?? source.batch
  const mutation = editing && action === 'edit'
    || canonical === 'ff_replace' && action === 'replace'
    || canonical === 'ff_edit_choice'
    || canonical === 'ff_file' && ['create', 'copy', 'remove', 'move', 'copy_code', 'move_code'].includes(action)
    || canonical === 'ff_rollback'
  return { version: 1, tool, workspace, action, request, result,
    committed: mutation && Number.isSafeInteger(batch) && Number(batch) > 0 && source.dryRun !== true }
}
