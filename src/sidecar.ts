/** Persistent JSON-lines transport; failed or cancelled mutations are never replayed. */
import { spawn, type ChildProcessWithoutNullStreams } from 'node:child_process'
import { createInterface, type Interface } from 'node:readline'
import { existsSync, statSync } from 'node:fs'
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import { dataDir } from './data-dir.ts'

export interface SidecarError {
  code: 'EPAGE' | 'ECURSOR' | 'EREV' | 'EAMBIG' | 'ESYNTAX' | 'EIO' | 'EPARAM' | 'ESTOREACCESS' | 'ELOCKBUSY'
  message: string
  recover: string
}
/** Opt in with call({ method, metrics: true, ... }). Times are microseconds. */
export interface SidecarMetrics {
  pendingAhead: number
  /** Enqueue to dispatch includes inbound transport; the upper bound includes the return path too. */
  queueUs: number
  queueSource: 'enqueue' | 'upperBound'
  executeUs: number
  roundTripUs: number
  sourceCache: { hits: number; misses: number }
  semanticCache: { hits: number; misses: number; diskHits: number }
}
export interface SidecarResponse {
  metrics?: SidecarMetrics
  v?: 2
  ok?: boolean
  rendered?: string
  value?: Record<string, unknown>
  error?: SidecarError | string
}
export type SidecarRequest = Record<string, unknown> & { id: number; method: string }
const BOOT_TIMEOUT_MS = 30_000
const CALL_TIMEOUT_MS = 120_000
const KILL_GRACE_MS = 2_000
const MAX_LINE_BYTES = 32 * 1024 * 1024

type Pending = {
  mutating: boolean
  resolve(response: SidecarResponse): void
  reject(error: Error): void
  cleanup(): void
}

export const PROJECT_READS = ['info','list','select','check','topics','members','canvas','report'] as const
export const PROJECT_WRITES = ['create','register','todo','archive','restore','topic','layer','unlayer'] as const
export const isProjectWrite = (action:unknown) => PROJECT_WRITES.some(name => name===action)

function mutates(request: Omit<SidecarRequest, 'id'>): boolean {
  return request.method === 'project' && isProjectWrite(request.action)
    || request.method === 'opsCommit' || request.method === 'edit' && request.dryRun !== true
    || request.method === 'fileops' && request.action !== 'stat'
    || request.method === 'rollback' && request.dryRun !== true
}

function resolveOverrideBinary(override: string, name: string): string {
  if (existsSync(override)) {
    return statSync(override).isDirectory() ? path.join(override, name) : override
  }
  if (override.endsWith(path.sep) || override.endsWith('/')) return path.join(override, name)
  const base = path.basename(override).toLowerCase()
  if (base === name.toLowerCase() || base.endsWith('.exe') || base.includes('dsh_forge_indexer')) {
    return override
  }
  return path.join(override, name)
}

export class Sidecar {
  private child: ChildProcessWithoutNullStreams | undefined
  private lines: Interface | undefined
  private nextId = 1
  private readonly pending = new Map<number, Pending>()
  private starting: Promise<void> | undefined
  private recycleWhenDrained = false
  private disposed = false

  constructor(private readonly binaryPath: string) {}

  static defaultBinary(): string {
    const name = process.platform === 'win32' ? 'dsh_forge_indexer.exe' : 'dsh_forge_indexer'
    const override = process.env.DSH_FORGE_NG_SIDECAR
    // Both src/ and code-split lib/chunks/ import this transport.
    const root = path.dirname(fileURLToPath(import.meta.resolve('dsh-forge-ng/package.json')))
    const candidates = [
      ...(override ? [resolveOverrideBinary(override, name)] : []),
      path.resolve(root, 'rust_indexer/bin', name),
      path.resolve(root, 'rust_indexer/target/release', name),
      path.resolve(root, 'rust_indexer/target/debug', name),
    ]
    return candidates.find(candidate => existsSync(candidate)) ?? candidates[0]!
  }

  async call(request: Omit<SidecarRequest, 'id'>, signal?: AbortSignal): Promise<SidecarResponse> {
    signal?.throwIfAborted()
    if (this.disposed) throw new Error('forge-core is disposed')
    await this.waitForStart(signal)
    signal?.throwIfAborted()
    const child = this.child
    if (!child) throw new Error('forge-core exited before the request was sent')
    this.setIdle(false)
    return this.exchange(child, request, signal)
  }

  /** Allow Node to exit while this sidecar sits idle between requests. */
  setIdle(idle: boolean): void {
    const child = this.child
    if (!child) return
    const toggle = (handle: unknown) => {
      const target = handle as { ref?: () => void; unref?: () => void } | null | undefined
      if (idle) target?.unref?.()
      else target?.ref?.()
    }
    toggle(child)
    toggle(child.stdin)
    toggle(child.stdout)
    toggle(child.stderr)
  }

  async run(request: Omit<SidecarRequest, 'id'>, signal?: AbortSignal): Promise<{ rendered: string; value: Record<string, unknown> }> {
    const response = await this.call(request, signal)
    if (response.error) {
      if (typeof response.error === 'string') throw new Error(response.error)
      throw new SidecarCallError(response.error)
    }
    if (response.v !== 2 || !response.value) throw new Error(`forge-core ${request.method}: invalid response envelope`)
    return { rendered: response.rendered ?? '', value: response.value }
  }

  async ping(): Promise<boolean> {
    try { return (await this.call({ method: 'ping' })).ok === true }
    catch { return false }
  }

  dispose(): void {
    this.disposed = true
    this.dropChild(this.child, new Error('forge-core disposed; inspect any in-flight mutation before retrying'))
  }

  private waitForStart(signal?: AbortSignal): Promise<void> {
    const starting = this.ensureStarted()
    if (!signal) return starting
    if (signal.aborted) {
      starting.catch(() => {})
      return Promise.reject(signal.reason instanceof Error ? signal.reason : new Error('forge-core call aborted'))
    }
    return new Promise<void>((resolve, reject) => {
      const onAbort = () => reject(signal.reason instanceof Error ? signal.reason : new Error('forge-core call aborted'))
      signal.addEventListener('abort', onAbort, { once: true })
      starting.then(
        () => { signal.removeEventListener('abort', onAbort); resolve() },
        error => { signal.removeEventListener('abort', onAbort); reject(error) },
      )
    })
  }

  private async ensureStarted(): Promise<void> {
    if (this.starting) return this.starting
    if (this.child && this.child.exitCode === null && this.child.signalCode === null && !this.child.killed) return
    if (this.child) this.dropChild(this.child, new Error('forge-core exited; in-flight effects may be unknown'))
    const attempt = this.start()
    this.starting = attempt
    try { await attempt }
    finally { if (this.starting === attempt) this.starting = undefined }
  }

  private async start(): Promise<void> {
    if (!existsSync(this.binaryPath)) throw new Error(`forge-core binary missing at ${this.binaryPath} — build with cargo build --release (in rust_indexer/)`)
    // The host ledger reader and every worker must agree on one absolute root.
    // Never switch stores on a write failure: the old journal may be pending.
    const child = spawn(this.binaryPath, [], {
      stdio: ['pipe', 'pipe', 'pipe'], windowsHide: true,
      env: { ...process.env, DSH_FORGE_DATA_DIR: dataDir() },
    }) as ChildProcessWithoutNullStreams
    this.child = child
    child.on('error', error => this.dropChild(child, error))
    child.once('exit', (code, signal) => this.dropChild(child, new Error(`forge-core exited (${signal ?? code}); inspect in-flight mutations before retrying`)))
    child.stdin.on('error', error => this.dropChild(child, error))
    child.stdout.on('error', error => this.dropChild(child, error))
    child.stderr.on('error', error => this.dropChild(child, error))
    child.stderr.on('data', (chunk: Buffer) => { if (process.env.DSH_FORGE_NG_DEBUG) process.stderr.write(`[forge-core] ${chunk}`) })
    let bufferedLineBytes = 0
    child.stdout.on('data', (chunk: Buffer) => {
      if (this.child !== child) return
      const firstNewline = chunk.indexOf(0x0a)
      if (firstNewline === -1) {
        bufferedLineBytes += chunk.length
      } else {
        if (bufferedLineBytes + firstNewline > MAX_LINE_BYTES) {
          this.dropChild(child, new Error(`forge-core output line exceeded ${MAX_LINE_BYTES} bytes`))
          return
        }
        const lastNewline = chunk.lastIndexOf(0x0a)
        bufferedLineBytes = chunk.length - lastNewline - 1
      }
      if (bufferedLineBytes > MAX_LINE_BYTES) {
        this.dropChild(child, new Error(`forge-core output line exceeded ${MAX_LINE_BYTES} bytes`))
      }
    })
    const lines = createInterface({ input: child.stdout, crlfDelay: Infinity })
    this.lines = lines
    lines.on('line', line => this.onLine(child, line))
    lines.once('close', () => this.dropChild(child, new Error('forge-core output closed; in-flight effects may be unknown')))
    const response = await this.exchange(child, { method: 'ping' }, undefined, BOOT_TIMEOUT_MS)
    if (response.ok !== true) {
      const error = new Error('forge-core failed its startup ping')
      this.dropChild(child, error)
      throw error
    }
  }

  private exchange(child: ChildProcessWithoutNullStreams, request: Omit<SidecarRequest, 'id'>, signal?: AbortSignal, timeout = CALL_TIMEOUT_MS): Promise<SidecarResponse> {
    signal?.throwIfAborted()
    const id = this.nextId++
    const started = request.metrics === true ? performance.now() : undefined
    const frame = started === undefined ? { ...request, id } : {
      ...request, id, enqueuedAtUs: Math.round((performance.timeOrigin + started) * 1_000),
    }
    const wire = JSON.stringify(frame) + '\n'
    return new Promise((resolve, reject) => {
      // After dispatch, a mutation must settle before its host lock is released.
      // Cancellation is checked before sending; it never replays or detaches a write.
      const isMutating = mutates(request)
      const abortable = !isMutating
      const onAbort = () => this.settle(id, undefined, new Error('forge-core call aborted'))
      const timer = setTimeout(() => {
        const error = new Error(`forge-core ${request.method} timed out after ${timeout}ms; in-flight effects may be unknown`)
        const hasOtherMutation = !isMutating && [...this.pending.entries()].some(([pendingId, entry]) => pendingId !== id && entry.mutating)
        if (hasOtherMutation) {
          this.recycleWhenDrained = true
          this.settle(id, undefined, error)
        } else {
          this.dropChild(child, error)
        }
      }, timeout)
      const pendingAhead = this.pending.size
      this.pending.set(id, {
        mutating: isMutating,
        resolve: started === undefined ? resolve : response => {
          if (response.metrics) {
            const metrics = response.metrics
            metrics.pendingAhead = pendingAhead
            metrics.roundTripUs = Math.round((performance.now() - started) * 1_000)
            // Node's epoch estimate and Rust's wall clock can drift apart. A
            // queue estimate cannot exceed the non-execution part of the RPC.
            const upperBound = Math.max(0, metrics.roundTripUs - metrics.executeUs)
            if (metrics.queueUs == null || metrics.queueUs > upperBound) {
              metrics.queueUs = upperBound
              metrics.queueSource = 'upperBound'
            } else {
              metrics.queueSource = 'enqueue'
            }
          }
          resolve(response)
        },
        reject,
        cleanup: () => { clearTimeout(timer); signal?.removeEventListener('abort', onAbort) },
      })
      if (abortable) signal?.addEventListener('abort', onAbort, { once: true })
      try {
        child.stdin.write(wire, error => { if (error) this.dropChild(child, error) })
      } catch (error) {
        this.dropChild(child, error instanceof Error ? error : new Error(String(error)))
      }
    })
  }

  private onLine(child: ChildProcessWithoutNullStreams, line: string): void {
    if (this.child !== child) return
    if (line === '') return
    if (Buffer.byteLength(line, 'utf8') > MAX_LINE_BYTES) {
      this.dropChild(child, new Error(`forge-core output line exceeded ${MAX_LINE_BYTES} bytes`))
      return
    }
    let response: SidecarResponse & { id?: number }
    try {
      response = JSON.parse(line)
    } catch (error) {
      const snippet = line.length > 200 ? `${line.slice(0, 200)}…` : line
      this.dropChild(child, new Error(`forge-core sent malformed JSON (${error instanceof Error ? error.message : String(error)}): ${snippet}`))
      return
    }
    if (!response || typeof response !== 'object' || typeof response.id !== 'number') {
      this.dropChild(child, new Error('forge-core sent invalid response frame without numeric id'))
      return
    }
    this.settle(response.id, response)
  }

  private settle(id: number, response?: SidecarResponse, error?: Error): void {
    const entry = this.pending.get(id)
    if (!entry) return
    this.pending.delete(id)
    entry.cleanup()
    if (this.pending.size === 0) {
      if (this.recycleWhenDrained && this.child) {
        this.recycleWhenDrained = false
        this.dropChild(this.child, new Error('forge-core recycled after read timeout'))
      } else {
        this.setIdle(true)
      }
    }
    if (error) entry.reject(error)
    else entry.resolve(response!)
  }

  private dropChild(child: ChildProcessWithoutNullStreams | undefined, error: Error): void {
    if (!child || this.child !== child) return
    this.child = undefined
    this.starting = undefined
    this.recycleWhenDrained = false
    const lines = this.lines
    this.lines = undefined
    try { lines?.close() } catch { /* already closed */ }
    for (const id of this.pending.keys()) this.settle(id, undefined, error)
    try { child.stdin.end() } catch { /* already closed */ }
    try { child.kill() } catch { /* already exited */ }
    if (process.platform !== 'win32' && child.exitCode === null && child.signalCode === null) {
      const forceKill = setTimeout(() => {
        if (child.exitCode === null && child.signalCode === null) {
          try { child.kill('SIGKILL') } catch { /* already exited */ }
        }
      }, KILL_GRACE_MS)
      forceKill.unref?.()
      child.once('exit', () => clearTimeout(forceKill))
    }
  }
}

export class SidecarCallError extends Error {
  constructor(readonly detail: SidecarError) {
    super(`${detail.code}: ${detail.message}${detail.recover ? ` — ${detail.recover}` : ''}`)
  }
}
