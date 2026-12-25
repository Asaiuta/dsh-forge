/**
 * Read model for the ledger tab in the sidebar.
 *
 * Everything here projects state that already exists on disk — batch records
 * from `ledger.jsonl`, the content-addressed snapshots they point at, and the
 * archived verification records — into plain JSON. No new file, no write path,
 * no git. A workspace forge has never written reads as an empty list rather
 * than as an error, because "this workspace has no construction history" is an
 * answer, not a failure.
 *
 * Diffs are rendered per batch and only when asked for: `snapshotDiff` previews
 * complete local hunks under an 8 KiB budget. Oversized hunks are explicit;
 * the snapshot viewer can retrieve complete text in fragments. Both surfaces use
 * the same snapshot patch generator, independent of current workspace bytes.
 *
 * @module dsh-forge/ledger-api
 */

import { createHash, randomBytes } from 'node:crypto'

export class LedgerApiError extends Error {
  constructor(message: string, public status: 400 | 409 | 503 = 400) { super(message) }
}
export interface LedgerListOptions { limit?: number; keyword?: string; pathContains?: string; actor?: string; kind?: string; teamId?: string; teamTaskId?: string; agentName?: string; parentAgentName?: string; cursor?: string; file?: string; sessionScope?: { rootSessionId: string; rootAgentId: string } }
interface PageCursor { workspace: string; filter: string; anchor: number; before: number; fingerprint: string; expires: number }
const cursors = new Map<string, PageCursor>()
const CURSOR_TTL = 10 * 60_000
function digest(value: unknown): string { return createHash('sha256').update(JSON.stringify(value)).digest('hex') }

export function ledgerBatchVisibleToSession(batch: { dsh?: LedgerBatch['dsh'] }, scope: Pick<DshSessionScope, 'rootSessionId' | 'rootAgentId'>): boolean {
  const origin = batch.dsh
  return !!origin && (origin.rootSessionId === scope.rootSessionId
    || (!origin.rootSessionId && origin.sessionId === scope.rootSessionId))
}

import { getBlob, readLedgerTail, storeFor, type LedgerBatch, type LedgerNode, type StorePaths } from './ledger.ts'
import type { DshSessionScope } from './dsh-identity.ts'
import { snapshot, snapshotDiff } from './history.ts'
import { applicabilityOf, listRecords, readRevision } from './verification.ts'
import { readNode } from './history.ts'
import { addLineStats, emptyLineStats, nodeLineStats, type LineStats } from './line-stats.ts'

/** Requests are bounded here as well as in the route, so a caller cannot page forever. */
const MAX_BATCHES = 200
const DEFAULT_BATCHES = 50

/** One file a batch touched, as the list shows it. */
export interface LedgerFileRow {
  file: string
  op: LedgerNode['op']
  bytes: number
}

/**
 * The archived verdict for a batch.
 *
 * `recorded` and `effective` are two separate facts and stay separate: a record
 * whose inputs have moved since is `applicable: false` and `effective: 'stale'`
 * while `recorded` keeps what was actually decided. Collapsing them into one
 * word would let an old pass read as a current pass.
 */
export interface LedgerCheckRow {
  kind: string
  files: string[]
  checks: number
  dependencyScope?: import('./verification.ts').DependencyScope
  id: string
  recorded: string
  effective: string
  applicable: boolean
  drifted: string[]
  finishedAt: string
}

/** One batch, newest first in the list. */
export interface LedgerBatchRow {
  id: number
  ts: number
  kind: string
  reason: string
  actor: string
  dsh?: LedgerBatch['dsh']
  reverted?: number
  attribution?: LedgerBatch['attribution']
  files: LedgerFileRow[]
  lineChanges?: LineStats
  check?: LedgerCheckRow
}

/** One node's snapshot diff inside an opened batch. */
export interface LedgerDetailNode {
  node: string
  file: string
  op: LedgerNode['op']
  diff: string
  binary: boolean
  truncated: boolean
  /** Set when a snapshot blob is missing or corrupt; `diff` then carries the reason. */
  unreadable?: true
  symbols?: LedgerSymbolChange[]
  symbolSkipped?: string
}

export interface LedgerListView {
  workspace: string
  batches: LedgerBatchRow[]
  /** All matching batches in this cursor's fixed ledger snapshot. */
  total: number
  /** Batches returned on this page, after the limit is applied. */
  returned: number
  nextCursor?: string
  verification: { revision: number; records: number; updatedAt?: string }
  summary: { changes: number; files: number; lastActivity: number; lineChanges: LineStats }
  actors: string[]
  signers: Array<{ sessionId: string; agentId: string; agentName: string; parentAgentName?: string }>
}

export interface LedgerSymbolChange {
  node: string
  path: string
  change: 'added' | 'modified' | 'removed'
  qualifiedName: string
  kind: string
  ambiguousIdentity?: boolean
  before?: [number, number]
  after?: [number, number]
}

export interface LedgerBatchView {
  batch: LedgerBatchRow
  nodes: LedgerDetailNode[]
  symbolStatus?: 'complete' | 'partial' | 'unavailable'
}

function toRow(batch: LedgerBatch, check: LedgerCheckRow | undefined): LedgerBatchRow {
  return {
    id: batch.id,
    ts: batch.ts,
    kind: batch.kind,
    reason: batch.reason,
    actor: batch.actor,
    ...(batch.dsh ? { dsh: batch.dsh } : {}),
    ...(batch.reverted === undefined ? {} : { reverted: batch.reverted }),
    ...(batch.attribution ? { attribution: batch.attribution } : {}),
    files: batch.nodes.map((node) => ({ file: node.file, op: node.op, bytes: node.bytes })),
    ...(check === undefined ? {} : { check }),
  }
}

/** Rerunning the same recipe on the same selection supersedes it. A different
 * command or input set cannot retire a failure. Show the most consequential
 * result, preferring test evidence over a successful process exit. */
function checksByBatch(store: StorePaths, ids: readonly number[]): Map<number, LedgerCheckRow> {
  const result = new Map<number, LedgerCheckRow>()
  if (ids.length === 0) return result
  const wanted = new Set(ids)
  const { records } = listRecords(store, { batchIds: [...wanted] })
  const seen = new Set<string>()
  // Shared only by the checks displayed on this read. Never reuse hashes across refreshes.
  const hashes = new Map<string,string>()
  const rank = (row: LedgerCheckRow) => row.effective === 'failed' ? 5 : row.effective === 'stale' ? 4
    : row.effective !== 'passed' ? 3 : row.kind === 'process' ? 1 : 2
  for (const record of records) { // listRecords is newest first
    const tracked = (record.afterHashes ?? []).map(f => f.file)
    // Discovered files may change on rerun. Only the caller's selection identifies the recipe.
    const selection = tracked.slice(0, record.dependencyScope?.selected).sort()
    const files = tracked.sort()
    const kind = record.checks.length === 1 ? record.checks[0]!.kind : 'combined'
    const fresh = record.batchIds.filter(batch => {
      const key = JSON.stringify([batch, kind, record.provenance, record.recipeId ?? record.id, selection])
      if (!wanted.has(batch) || seen.has(key)) return false
      seen.add(key)
      return true
    })
    if (!fresh.length) continue
    const view = applicabilityOf(record, store.root, hashes)
    const row: LedgerCheckRow = {
      kind, files, checks: 1,
      ...(record.dependencyScope ? {dependencyScope:record.dependencyScope} : {}),
      id: record.id,
      recorded: view.verdict.status,
      effective: view.effective,
      applicable: view.applicable,
      drifted: view.drifted,
      finishedAt: record.finishedAt,
    }
    for (const batch of fresh) {
      const current = result.get(batch)
      const selected = current && rank(current) >= rank(row) ? current : row
      result.set(batch, { ...selected, checks: (current?.checks ?? 0) + 1 })
    }
  }
  return result
}

/**
 * Batch summaries for one workspace, newest first.
 *
 * @param workspace - absolute workspace root; the store is derived from it.
 * @param limit - how many recent batches to return, clamped to {@link MAX_BATCHES}.
 */
export function ledgerList(workspace: string, options: number | LedgerListOptions = DEFAULT_BATCHES): LedgerListView {
  const store = storeFor(workspace)
  const input = typeof options === 'number' ? { limit: options } : options
  const limit = input.limit ?? DEFAULT_BATCHES
  if (!Number.isFinite(limit)) throw new LedgerApiError('limit must be finite')
  const count = Math.min(Math.max(1, Math.trunc(limit)), MAX_BATCHES)
  const filters = { keyword: (input.keyword ?? '').trim().toLowerCase(), pathContains: (input.pathContains ?? '').trim().toLowerCase(), actor: (input.actor ?? '').trim(), kind: (input.kind ?? '').trim(), teamId: (input.teamId ?? '').trim(), teamTaskId: (input.teamTaskId ?? '').trim(), agentName: (input.agentName ?? '').trim(), parentAgentName: (input.parentAgentName ?? '').trim() }
  if (filters.kind && !['edit', 'rollback', 'external', 'project'].includes(filters.kind)) throw new LedgerApiError('invalid kind')
  // HTTP callers can supply a live session scope containing the Agent's Cordis context.
  const sessionScope = input.sessionScope && {
    rootSessionId: input.sessionScope.rootSessionId,
    rootAgentId: input.sessionScope.rootAgentId,
  }
  const matchesFile = (batch: LedgerBatch) => !input.file || batch.nodes.some(node => node.file === input.file)
  const matchesSession = (batch: LedgerBatch) => !sessionScope || ledgerBatchVisibleToSession(batch, sessionScope)
  const filter = JSON.stringify({ ...filters, limit: count, file: input.file, sessionScope })
  const all = readLedgerTail(store, Number.MAX_SAFE_INTEGER)
  const now = Date.now()
  for (const [key, value] of cursors) if (value.expires <= now) cursors.delete(key)
  let anchor = all.at(-1)?.id ?? 0
  let before = Number.MAX_SAFE_INTEGER
  const fingerprintOf = (batches: LedgerBatch[]) => digest(batches)
  let fingerprint = fingerprintOf(all)
  if (input.cursor !== undefined) {
    const cursor = cursors.get(input.cursor)
    if (!cursor || cursor.workspace !== store.root || cursor.filter !== filter) throw new LedgerApiError('cursor expired or does not match workspace/filter', 409)
    anchor = cursor.anchor; before = cursor.before
    fingerprint = fingerprintOf(all.filter(batch => batch.id <= anchor))
    if (fingerprint !== cursor.fingerprint) throw new LedgerApiError('cursor ledger snapshot changed', 409)
  }
  const scopedSnapshot = all.filter(batch => batch.id <= anchor && matchesSession(batch))
  const matchingSnapshot = scopedSnapshot.filter(batch => matchesFile(batch)
    && (!filters.actor || batch.actor === filters.actor)
    && (!filters.teamId || batch.dsh?.teamId === filters.teamId)
    && (!filters.teamTaskId || batch.dsh?.task?.id === filters.teamTaskId)
    && (!filters.agentName || batch.dsh?.agentName === filters.agentName)
    && (!filters.parentAgentName || batch.dsh?.parentAgentName === filters.parentAgentName)
    && (!filters.kind || batch.kind === filters.kind)
    && (!filters.pathContains || batch.nodes.some(node => node.file.toLowerCase().includes(filters.pathContains)))
    && (!filters.keyword || [batch.reason, batch.actor, batch.kind, batch.dsh?.agentName, batch.dsh?.parentAgentName, batch.dsh?.task?.id, batch.dsh?.task?.subject, ...batch.nodes.map(node => node.file)].join('\n').toLowerCase().includes(filters.keyword))).reverse()
  const lineChanges = emptyLineStats(), files = new Set<string>(), deltas = new Map<number, LineStats>()
  let changes = 0
  for (const batch of matchingSnapshot) {
    for (const node of batch.nodes) { changes++; files.add(node.file) }
  }
  const matches = matchingSnapshot.filter(batch => batch.id < before)
  const batches = matches.slice(0, count)
  for (const batch of batches) {
    const delta = emptyLineStats()
    for (const node of batch.nodes) addLineStats(delta, nodeLineStats(store, node))
    addLineStats(lineChanges, delta)
    deltas.set(batch.id, delta)
  }
  let nextCursor: string | undefined
  if (matches.length > batches.length) {
    nextCursor = randomBytes(24).toString('base64url')
    if (cursors.size >= 512) cursors.delete(cursors.keys().next().value!)
    cursors.set(nextCursor, { workspace: store.root, filter, anchor, before: batches.at(-1)!.id, fingerprint, expires: now + CURSOR_TTL })
  }
  const checks = checksByBatch(store, batches.map(batch => batch.id))
  const signers = new Map<string, { sessionId: string; agentId: string; agentName: string; parentAgentName?: string }>()
  for (const batch of scopedSnapshot) {
    const dsh = batch.dsh
    if (!dsh) continue
    signers.set(dsh.sessionId, { sessionId: dsh.sessionId, agentId: dsh.agentId, agentName: dsh.agentName,
      ...(dsh.parentAgentName ? { parentAgentName: dsh.parentAgentName } : {}) })
  }
  return { workspace: store.root, batches: batches.map(batch => ({ ...toRow(batch, checks.get(batch.id)), lineChanges: deltas.get(batch.id) })), total: matchingSnapshot.length, returned: batches.length,
    summary: { changes, files: files.size, lastActivity: matchingSnapshot.reduce((ts, batch) => Math.max(ts, batch.ts), 0), lineChanges },
    actors: [...new Set(scopedSnapshot.map(batch => batch.actor))].sort(),
    signers: [...signers.values()].sort((a, b) => a.agentName.localeCompare(b.agentName) || a.sessionId.localeCompare(b.sessionId)),
    verification: readRevision(store), ...(nextCursor ? { nextCursor } : {}) }
}

/**
 * One batch with its per-file diffs.
 *
 * @returns `undefined` when the id names no batch in this workspace's ledger.
 */
export function ledgerBatchDetail(workspace: string, id: number, sessionScope?: Pick<DshSessionScope, 'rootSessionId' | 'rootAgentId'>): LedgerBatchView | undefined {
  const store = storeFor(workspace)
  const batch = readLedgerTail(store, Number.MAX_SAFE_INTEGER).find((candidate) => candidate.id === id)
  if (batch === undefined || sessionScope && !ledgerBatchVisibleToSession(batch, sessionScope)) return undefined
  const nodes = batch.nodes.map((node, index): LedgerDetailNode => {
    const address = `b${batch.id}:n${index}`
    try {
      const rendered = snapshotDiff(snapshot(store, node.before), snapshot(store, node.after), node.file)
      return { node: address, file: node.file, op: node.op, ...rendered }
    } catch (error) {
      // A missing blob is a fact about the store, not a reason to fail the whole
      // batch: the other nodes are still readable.
      return {
        node: address,
        file: node.file,
        op: node.op,
        diff: error instanceof Error ? error.message : String(error),
        binary: false,
        truncated: false,
        unreadable: true,
      }
    }
  })
  return { batch: toRow(batch, checksByBatch(store, [batch.id]).get(batch.id)), nodes }
}

export interface LedgerSnapshotPage {
 node: string; file: string; side: 'before' | 'after'; hash: string | null
 status: 'text' | 'absent' | 'binary' | 'unreadable'; bytes: number; total: number; offset: number; nextOffset: number | null; text?: string
}
/** Immutable UTF-8 text is paged by UTF-16 code units; concatenating pages is lossless. */
export function ledgerNodeSnapshot(workspace: string, address: string, side: 'before' | 'after', offset = 0, limit = 32768, sessionScope?: Pick<DshSessionScope, 'rootSessionId' | 'rootAgentId'>): LedgerSnapshotPage {
 if (side !== 'before' && side !== 'after') throw new LedgerApiError('side must be before or after')
 if (!Number.isSafeInteger(offset) || offset < 0 || !Number.isSafeInteger(limit) || limit < 1 || limit > 65536) throw new LedgerApiError('invalid snapshot offset/limit')
 const store = storeFor(workspace)
 const batches = readLedgerTail(store, Number.MAX_SAFE_INTEGER)
 if (sessionScope) {
  const batchId = /^b([1-9]\d*):n(?:0|[1-9]\d*)$/.exec(address)?.[1]
  const batch = batchId ? batches.find(item => item.id === Number(batchId)) : undefined
  if (!batch || !ledgerBatchVisibleToSession(batch, sessionScope)) throw new LedgerApiError('ledger batch not found', 409)
 }
 const { node } = readNode(store, address, batches), hash = node[side]
 const base: LedgerSnapshotPage = { node: address, file: node.file, side, hash, status: 'absent', bytes: 0, total: 0, offset, nextOffset: null }
 if (hash === null) return base
 const bytes = getBlob(store, hash)
 if (bytes === null) return { ...base, status: 'unreadable' }
 if (bytes.includes(0)) return { ...base, status: 'binary', bytes: bytes.length }
 let text: string
 try { text = new TextDecoder('utf-8', { fatal: true, ignoreBOM: true }).decode(bytes) }
 catch { return { ...base, status: 'binary', bytes: bytes.length } }
 if (offset > text.length) throw new LedgerApiError('snapshot offset exceeds text length')
 const end = Math.min(text.length, offset + limit)
 return { ...base, status: 'text', bytes: bytes.length, total: text.length, text: text.slice(offset, end), nextOffset: end < text.length ? end : null }
}
