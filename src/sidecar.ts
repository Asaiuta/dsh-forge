/** Persistent JSON-lines transport; failed or cancelled mutations are never replayed. */
import { spawn, type ChildProcessWithoutNullStreams } from 'node:child_process'
import { createInterface } from 'node:readline'
import { existsSync, statSync } from 'node:fs'
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import os from 'node:os'

export interface SidecarError {
  code: 'EPAGE' | 'ECURSOR' | 'EREV' | 'EAMBIG' | 'ESYNTAX' | 'EIO' | 'EPARAM'
  message: string
  recover: string
}
export interface SidecarResponse {
  v?: 2
  ok?: boolean
  rendered?: string
  value?: Record<string, unknown>
  error?: SidecarError | string
}
export type SidecarRequest = Record<string, unknown> & { id: number; method: string }
const BOOT_TIMEOUT_MS = 30_000
const CALL_TIMEOUT_MS = 120_000

type Pending = {
  resolve(response: SidecarResponse): void
  reject(error: Error): void
  cleanup(): void
}

export const PROJECT_READS = ['info','list','select','check','topics','members','canvas','report'] as const
export const PROJECT_WRITES = ['create','register','todo','archive','restore','topic','layer','unlayer'] as const
export const isProjectWrite = (action:unknown) => PROJECT_WRITES.some(name => name===action)

function mutates(request: Omit<SidecarRequest, 'id'>): boolean {
  return request.method === 'project' && isProjectWrite(request.action)
    || request.method === 'queryCommit' || request.method === 'edit' && request.dryRun !== true
    || request.method === 'fileops' && request.action !== 'stat'
    || request.method === 'rollback' && request.dryRun === false
}

export class Sidecar {
  private child: ChildProcessWithoutNullStreams | undefined
  private nextId = 1
  private readonly pending = new Map<number, Pending>()
  private starting: Promise<void> | undefined
  private disposed = false

  constructor(private readonly binaryPath: string) {}

  static defaultBinary(): string {
    const name = process.platform === 'win32' ? 'dsh_forge_indexer.exe' : 'dsh_forge_indexer'
    const override = process.env.DSH_FORGE_NG_SIDECAR
    // Both src/ and code-split lib/chunks/ import this transport.
    const root = path.dirname(fileURLToPath(import.meta.resolve('dsh-forge-ng/package.json')))
    const candidates = [
      ...(override ? [existsSync(override) && statSync(override).isFile() ? override : path.join(override, name)] : []),
      path.resolve(root, 'rust_indexer/bin', name),
      path.resolve(root, 'rust_indexer/target/release', name),
      path.resolve(root, 'rust_indexer/target/debug', name),
    ]
    return candidates.find(candidate => existsSync(candidate)) ?? candidates[0]!
  }

  async call(request: Omit<SidecarRequest, 'id'>, signal?: AbortSignal): Promise<SidecarResponse> {
    signal?.throwIfAborted()
    if (this.disposed) throw new Error('forge-core is disposed')
    await this.ensureStarted()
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
    const child = spawn(this.binaryPath, [], { stdio: ['pipe', 'pipe', 'pipe'], windowsHide: true }) as ChildProcessWithoutNullStreams
    this.child = child
    child.on('error', error => this.dropChild(child, error))
    child.once('exit', (code, signal) => this.dropChild(child, new Error(`forge-core exited (${signal ?? code}); inspect in-flight mutations before retrying`)))
    child.stdin.on('error', error => this.dropChild(child, error))
    child.stderr.on('data', (chunk: Buffer) => { if (process.env.DSH_FORGE_NG_DEBUG) process.stderr.write(`[forge-core] ${chunk}`) })
    const lines = createInterface({ input: child.stdout })
    lines.on('line', line => this.onLine(line))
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
    const wire = JSON.stringify({ ...request, id }) + '\n'
    return new Promise((resolve, reject) => {
      // After dispatch, a mutation must settle before its host lock is released.
      // Cancellation is checked before sending; it never replays or detaches a write.
      const abortable = !mutates(request)
      const onAbort = () => this.settle(id, undefined, new Error('forge-core call aborted'))
      const timer = setTimeout(() => this.dropChild(child,
        new Error(`forge-core ${request.method} timed out after ${timeout}ms; in-flight effects may be unknown`)), timeout)
      this.pending.set(id, {
        resolve, reject,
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

  private onLine(line: string): void {
    let response: SidecarResponse & { id?: number }
    try { response = JSON.parse(line) } catch { return }
    if (typeof response?.id === 'number') this.settle(response.id, response)
  }

  private settle(id: number, response?: SidecarResponse, error?: Error): void {
    const entry = this.pending.get(id)
    if (!entry) return
    this.pending.delete(id)
    entry.cleanup()
    if (error) entry.reject(error)
    else entry.resolve(response!)
  }

  private dropChild(child: ChildProcessWithoutNullStreams | undefined, error: Error): void {
    if (!child || this.child !== child) return
    this.child = undefined
    this.starting = undefined
    for (const id of this.pending.keys()) this.settle(id, undefined, error)
    try { child.stdin.end() } catch { /* already closed */ }
    try { child.kill() } catch { /* already exited */ }
  }
}

export class SidecarCallError extends Error {
  constructor(readonly detail: SidecarError) {
    super(`${detail.code}: ${detail.message}${detail.recover ? ` — ${detail.recover}` : ''}`)
  }
}

export function forgeDataDir(): string {
  return process.env.DSH_FORGE_DATA_DIR ?? path.join(os.homedir(), '.dsh', 'forge')
}
