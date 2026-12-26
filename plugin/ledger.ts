/**
 * Rust owns file transactions and new ledger batches. The HTTP read model also
 * recovers old append intents and writes verification metadata atomically.
 *
 * Layout per workspace:
 *   workspace.json  — { root } for display and orphan pruning
 *   ledger.jsonl    — one line per batch: { t:'b', id, ts, kind, reason, actor,
 *                     nodes: [...] }; batches are the unit of rollback.
 *   blobs/<sha>.gz  — gzip(raw file bytes), addressed by sha256 of the bytes.
 *
 * @module dsh-forge/ledger
 */

import { createHash, randomUUID } from 'node:crypto'
import { gunzipSync } from 'node:zlib'
import {
  existsSync, readFileSync, writeFileSync,
  rmSync, readdirSync, statSync, renameSync, openSync, closeSync, fsyncSync, realpathSync, ftruncateSync,
} from 'node:fs'
import path from 'node:path'
import { dataDir } from './data-dir.ts'
import { isSymbolicLink } from './fs-paths.ts'

/** Replace one file via a flushed sibling; the original survives failed writes. */
export function atomicWrite(file: string, bytes: Buffer | string): void {
  if (isSymbolicLink(file)) {
    throw new Error(`atomic replacement requires the real target path: ${file}`)
  }
  const temporary = `${file}.forge-${process.pid}-${randomUUID()}.tmp`
  let fd: number | undefined
  try {
    fd = openSync(temporary, 'wx', existsSync(file) ? statSync(file).mode : 0o666)
    writeFileSync(fd, bytes)
    fsyncSync(fd)
    closeSync(fd)
    fd = undefined
    // Windows may briefly deny replacement while another handle is closing.
    // Retry only these transient codes, with a short bounded total delay.
    for (let attempt = 0; ; attempt++) {
      try { renameSync(temporary, file); break }
      catch (cause) {
        const code = (cause as NodeJS.ErrnoException).code
        if (process.platform !== 'win32' || !['EPERM', 'EACCES', 'EBUSY'].includes(code ?? '') || attempt >= 3) throw cause
        Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 10 * (attempt + 1))
      }
    }
  } finally {
    if (fd !== undefined) closeSync(fd)
    rmSync(temporary, { force: true })
  }
}

// ---------------------------------------------------------------------------
// Store locations
// ---------------------------------------------------------------------------

/** Historical store digest folds case on every OS, unlike in-memory path keys. */
export function workspaceKey(root: string): string {
  return createHash('sha256').update(path.resolve(root).toLowerCase()).digest('hex').slice(0, 16)
}

export interface StorePaths {
  root: string
  dir: string
  ledgerFile: string
  blobsDir: string
}

export function storeFor(workspaceRoot: string): StorePaths {
  const requested = path.resolve(workspaceRoot)
  const root = existsSync(requested) ? realpathSync(requested) : requested
  let ledgerRoot = root
  const base = path.join(dataDir(), 'snapshots')
  let dir = path.join(base, workspaceKey(root))
  // Reuse historical alias/junction stores without moving or rewriting bytes.
  // Multiple stores for one canonical workspace need an explicit reconciliation.
  const matches: Array<{ dir: string; root: string }> = []
  if (existsSync(base)) {
    for (const entry of readdirSync(base)) {
      const candidate = path.join(base, entry)
      const meta = path.join(candidate, 'workspace.json')
      if (!existsSync(meta)) continue
      try {
        const saved = JSON.parse(readFileSync(meta, 'utf8')) as { root?: unknown }
        if (typeof saved.root === 'string' && existsSync(saved.root) && realpathSync(saved.root) === root) matches.push({ dir: candidate, root: saved.root })
      } catch { /* unrelated unreadable metadata */ }
    }
  }
  if (matches.length > 1) throw new Error(`multiple snapshot stores resolve to ${root}; reconcile histories before writing`)
  if (matches.length === 1) { dir = matches[0].dir; ledgerRoot = matches[0].root }
  return {
    // Existing node.file paths are relative to this persisted spelling.
    root: ledgerRoot,
    dir,
    ledgerFile: path.join(dir, 'ledger.jsonl'),
    blobsDir: path.join(dir, 'blobs'),
  }
}

// ---------------------------------------------------------------------------
// Blobs
// ---------------------------------------------------------------------------

export function getBlob(store: StorePaths, id: string, maxOutputLength?: number): Buffer | null {
  if (!/^[a-f0-9]{64}$/.test(id)) return null
  const target = path.join(store.blobsDir, `${id}.gz`)
  if (!existsSync(target)) return null
  try {
    if (maxOutputLength && statSync(target).size > maxOutputLength + 4096) return null
    const bytes = gunzipSync(readFileSync(target), { maxOutputLength })
    return createHash('sha256').update(bytes).digest('hex') === id ? bytes : null
  } catch {
    return null
  }
}

// ---------------------------------------------------------------------------
// Ledger records
// ---------------------------------------------------------------------------

export type BatchKind = 'edit' | 'rollback' | 'external' | 'project'

export interface LedgerNode {
  /** Workspace-relative path (forward slashes). */
  file: string
  op: 'update' | 'create' | 'delete' | 'external'
  before: string | null
  after: string | null
  bytes: number
  eol: 'CRLF' | 'LF' | 'CR'
  bom: boolean
}

export interface BatchAttribution { projectId: string; taskId?: string }

export interface DshLedgerTask {
  id: string
  revision: number
  subject: string
  ownerId: string
}

export interface DshLedgerOrigin {
  sessionId: string
  agentId: string
  rootSessionId?: string
  agentName: string
  parentAgentName?: string
  teamId?: string
  task?: DshLedgerTask
}

export interface LedgerBatch {
  t: 'b'
  id: number
  ts: number
  kind: BatchKind
  reason: string
  actor: string
  reverted?: number
  transaction?: string
  attribution?: BatchAttribution
  dsh?: DshLedgerOrigin
  operation?: { id: string; digest: string }
  nodes: LedgerNode[]
}

// ---------------------------------------------------------------------------
// Batch history
// ---------------------------------------------------------------------------

/** Read the last `max` batch lines (ledger has no content, lines stay small). */
export function readLedgerTail(store: StorePaths, max = 2000): LedgerBatch[] {
  return ledgerView(store).records.slice(-max)
}

interface LedgerView { fingerprint: string; records: LedgerBatch[]; tail: 'clean' | 'torn' | 'unterminated' }
const ledgerViews = new Map<string, LedgerView>()

function ledgerFingerprint(store: StorePaths): string {
  return [store.ledgerFile, path.join(store.dir, 'workspace.json')].map(file => {
    const stat = statSync(file, { bigint: true, throwIfNoEntry: false })
    return stat ? `${stat.dev}:${stat.ino}:${stat.size}:${stat.mtimeNs}:${stat.ctimeNs}` : 'absent'
  }).join('|')
}

function freezeRecord<T>(value: T): T {
  if (value && typeof value === 'object') {
    Object.values(value).forEach(freezeRecord)
    Object.freeze(value)
  }
  return value
}
function validateRecord(rec: LedgerBatch, previousId: number, line: number): void {
  const dsh = rec?.dsh
  const validDsh = dsh === undefined || !!dsh && typeof dsh === 'object' && !Array.isArray(dsh)
    && typeof dsh.sessionId === 'string' && !!dsh.sessionId.trim()
    && typeof dsh.agentId === 'string' && !!dsh.agentId.trim()
    && typeof dsh.agentName === 'string' && !!dsh.agentName.trim()
    && (dsh.rootSessionId === undefined || typeof dsh.rootSessionId === 'string' && !!dsh.rootSessionId.trim())
    && (dsh.parentAgentName === undefined || typeof dsh.parentAgentName === 'string' && !!dsh.parentAgentName.trim())
    && (dsh.teamId === undefined || typeof dsh.teamId === 'string' && !!dsh.teamId.trim())
    && (dsh.task === undefined || !!dsh.task && typeof dsh.task === 'object' && !Array.isArray(dsh.task)
      && typeof dsh.task.id === 'string' && !!dsh.task.id.trim()
      && Number.isSafeInteger(dsh.task.revision) && dsh.task.revision > 0
      && typeof dsh.task.subject === 'string' && !!dsh.task.subject.trim()
      && typeof dsh.task.ownerId === 'string' && dsh.task.ownerId === dsh.agentId && !!dsh.teamId)
    && Object.keys(dsh).every(key => ['sessionId', 'agentId', 'rootSessionId', 'agentName', 'parentAgentName', 'teamId', 'task'].includes(key))
    && (dsh.task === undefined || Object.keys(dsh.task).every(key => ['id', 'revision', 'subject', 'ownerId'].includes(key)))
  if (!rec || rec.t !== 'b' || !Number.isSafeInteger(rec.id) || rec.id !== previousId + 1
    || !Number.isFinite(rec.ts) || !['edit', 'rollback', 'external', 'project'].includes(rec.kind)
    || typeof rec.reason !== 'string' || typeof rec.actor !== 'string' || !Array.isArray(rec.nodes)
    || rec.attribution !== undefined && (!rec.attribution || typeof rec.attribution !== 'object' || Array.isArray(rec.attribution)
      || typeof rec.attribution.projectId !== 'string' || !rec.attribution.projectId.trim()
      || rec.attribution.taskId !== undefined && (typeof rec.attribution.taskId !== 'string' || !rec.attribution.taskId.trim())
      || Object.keys(rec.attribution).some(key => !['projectId', 'taskId'].includes(key)))
    || !validDsh
    || rec.operation !== undefined && (!rec.operation || typeof rec.operation.id !== 'string' || !/^[A-Za-z0-9][A-Za-z0-9_.:-]{0,79}$/.test(rec.operation.id) || typeof rec.operation.digest !== 'string' || !/^[a-f0-9]{64}$/.test(rec.operation.digest))
    || rec.nodes.some(node => !node || typeof node.file !== 'string' || !['update', 'create', 'delete', 'external'].includes(node.op)
      || ![node.before, node.after].every(hash => hash === null || typeof hash === 'string' && /^[a-f0-9]{64}$/.test(hash))
      || !Number.isSafeInteger(node.bytes) || node.bytes < 0 || !['LF', 'CRLF', 'CR'].includes(node.eol) || typeof node.bom !== 'boolean')
    // 'project' is legacy: the feature is gone, but ledgers that still hold
    // project batches must keep replaying instead of failing validation.
    || rec.kind === 'project' && rec.nodes.length !== 0) {
    throw new Error(`invalid ledger record at line ${line}; history preserved, writing refused`)
  }
}
function decodeLedger(store: StorePaths, text: string): { records: LedgerBatch[]; tail: LedgerView['tail'] } {
  const lines = text.split('\n')
  const out: LedgerBatch[] = []
  const meta = path.join(store.dir, 'workspace.json')
  let strict = existsSync(meta) && JSON.parse(readFileSync(meta, 'utf8')).projectLedger === true
  let torn = false
  for (let i = 0; i < lines.length; i++) {
    if (!lines[i].trim()) continue
    let value: unknown
    try {
      value = JSON.parse(lines[i])
    } catch {
      // Only old file-only stores can recover an uncommitted partial tail.
      if (i !== lines.length - 1 || text.endsWith('\n')) throw new Error(`corrupt ledger line ${i + 1}; history preserved, writing refused`)
      torn = true
      continue
    }
    const rec = value as LedgerBatch
    validateRecord(rec, out.at(-1)?.id ?? 0, i + 1)
    strict ||= rec.kind === 'project'
    out.push(freezeRecord(rec))
  }
  if (strict && torn) throw new Error('corrupt project ledger tail; project state unavailable, writing refused')
  return { records: out, tail: torn ? 'torn' : text && !text.endsWith('\n') ? 'unterminated' : 'clean' }
}

/** Recover ONLY bytes certified by a durable append intent, never an unknown tail. */
function recoverAppend(store: StorePaths): void {
  const intentFile = path.join(store.dir, 'ledger-append.json')
  if (!existsSync(intentFile)) return
  if (isSymbolicLink(intentFile) || isSymbolicLink(store.ledgerFile)) throw new Error('ledger append recovery refuses symbolic links')
  const intent = JSON.parse(readFileSync(intentFile, 'utf8')) as { version: number; offset: number; prefixHash: string; line: string }
  if (!intent || intent.version !== 1 || !Number.isSafeInteger(intent.offset) || intent.offset < 0
    || typeof intent.prefixHash !== 'string' || !/^[a-f0-9]{64}$/.test(intent.prefixHash)
    || typeof intent.line !== 'string' || !intent.line.endsWith('\n') || intent.line.slice(0, -1).includes('\n')) {
    throw new Error('invalid ledger append intent; history preserved, writing refused')
  }
  const raw = existsSync(store.ledgerFile) ? readFileSync(store.ledgerFile) : Buffer.alloc(0)
  const prefix = raw.subarray(0, intent.offset)
  const suffix = raw.subarray(intent.offset)
  const proposed = Buffer.from(intent.line)
  if (raw.length < intent.offset || createHash('sha256').update(prefix).digest('hex') !== intent.prefixHash
    || suffix.length > proposed.length || !suffix.equals(proposed.subarray(0, suffix.length))) {
    throw new Error('ledger append recovery bytes do not match intent; history preserved, writing refused')
  }
  const previous = decodeLedger(store, prefix.toString('utf8'))
  if (previous.tail !== 'clean') throw new Error('ledger append recovery requires a complete valid prefix')
  validateRecord(JSON.parse(intent.line), previous.records.at(-1)?.id ?? 0, previous.records.length + 1)
  if (suffix.length < proposed.length && suffix.length > 0) {
    atomicWrite(path.join(store.dir, `torn-ledger-${randomUUID()}.jsonl`), raw)
    const fd = openSync(store.ledgerFile, 'r+')
    try { ftruncateSync(fd, intent.offset); fsyncSync(fd) } finally { closeSync(fd) }
  } else if (suffix.length === proposed.length) {
    // The old process may have exited after the last write but before flush.
    const fd = openSync(store.ledgerFile, 'r+')
    try { fsyncSync(fd) } finally { closeSync(fd) }
  }
  // Complete bytes are committed; a strict prefix is uncommitted. File WAL
  // recovery uses the transaction id in the remaining validated ledger.
  rmSync(intentFile)
  ledgerViews.delete(store.ledgerFile)
}

function ledgerView(store: StorePaths): LedgerView {
  recoverAppend(store)
  const fingerprint = ledgerFingerprint(store)
  const cached = ledgerViews.get(store.ledgerFile)
  if (cached?.fingerprint === fingerprint) return cached
  // Read errors and complete corrupt lines are never an empty/older history.
  const raw = existsSync(store.ledgerFile) ? readFileSync(store.ledgerFile) : Buffer.alloc(0)
  const decoded = decodeLedger(store, raw.toString('utf8'))
  if (ledgerFingerprint(store) !== fingerprint) throw new Error('ledger changed while validating; retry with stable history')
  const view: LedgerView = { fingerprint, ...decoded }
  ledgerViews.set(store.ledgerFile, view)
  if (ledgerViews.size > 4) ledgerViews.delete(ledgerViews.keys().next().value!)
  return view
}

/** True when the store carries a write-ahead journal awaiting recovery. */
export function hasPendingTransaction(store: StorePaths): boolean {
  return existsSync(path.join(store.dir, 'transaction.json'))
}
