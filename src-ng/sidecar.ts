/**
 * forge-core sidecar client: spawn the Rust engine, speak protocol v2
 * (docs/ng-rewrite-spec.md §2) — one request per line, one response per line.
 *
 * The sidecar owns search/read/edit/guard/ledger semantics and every byte
 * budget; this client only transports. Responses are `{v:2, rendered, value}`
 * or `{v:2, error:{code, message, recover}}` — never thrown, never truncated
 * by this layer.
 *
 * @module dsh-forge-ng/sidecar
 */
import { spawn, type ChildProcessWithoutNullStreams } from 'node:child_process'
import { createInterface } from 'node:readline'
import { existsSync } from 'node:fs'
import path from 'node:path'
import os from 'node:os'

export interface SidecarError {
  code: 'EPAGE' | 'ECURSOR' | 'EREV' | 'EAMBIG' | 'ESYNTAX' | 'EIO' | 'EPARAM'
  message: string
  recover: string
}
export interface SidecarResponse {
  v: 2
  rendered?: string
  value?: Record<string, unknown>
  error?: SidecarError
}
export type SidecarRequest = Record<string, unknown> & { id: number; method: string }

const BOOT_TIMEOUT_MS = 30_000
const CALL_TIMEOUT_MS = 120_000

/**
 * One long-lived sidecar per plugin mount. A crash restarts once per call
 * attempt; in-flight callers reject with the underlying failure rather than
 * hanging on a dead pipe.
 */
export class Sidecar {
  private child: ChildProcessWithoutNullStreams | undefined
  private nextId = 1
  private readonly pending = new Map<number, { resolve: (r: SidecarResponse) => void; reject: (e: Error) => void; timer: NodeJS.Timeout }>()
  private starting: Promise<void> | undefined
  /** Set by the first failed boot; retries are pointless until the config changes. */
  private fatal: string | undefined

  constructor(private readonly binaryPath: string) {}

  static defaultBinary(): string {
    const candidates = [
      path.join(process.env.DSH_FORGE_NG_SIDECAR ?? '', 'dsh_forge_indexer.exe'),
      path.resolve(import.meta.dirname ?? '.', '../rust_indexer/target/release/dsh_forge_indexer.exe'),
      path.resolve(import.meta.dirname ?? '.', '../rust_indexer/target/debug/dsh_forge_indexer.exe'),
    ]
    for (const candidate of candidates) {
      if (candidate !== 'dsh_forge_indexer.exe' && existsSync(candidate)) return candidate
    }
    return candidates[1]!
  }

  /** Raw request. Resolves with the sidecar's response, error payloads included. */
  async call(request: Omit<SidecarRequest, 'id'>, signal?: AbortSignal): Promise<SidecarResponse> {
    if (this.fatal) throw new Error(`forge-core unavailable: ${this.fatal}`)
    await this.ensureStarted()
    const child = this.child!
    const id = this.nextId++
    const response = new Promise<SidecarResponse>((resolve, reject) => {
      const timer = setTimeout(() => {
        this.pending.delete(id)
        reject(new Error(`forge-core ${request.method} timed out after ${CALL_TIMEOUT_MS}ms`))
      }, CALL_TIMEOUT_MS)
      this.pending.set(id, { resolve, reject, timer })
    })
    const onAbort = () => {
      const entry = this.pending.get(id)
      if (entry) {
        clearTimeout(entry.timer)
        this.pending.delete(id)
        entry.reject(new Error('forge-core call aborted'))
      }
    }
    signal?.addEventListener('abort', onAbort, { once: true })
    try {
      child.stdin.write(JSON.stringify({ ...request, id }) + '\n')
    } catch (error) {
      this.pending.delete(id)
      this.dropChild()
      throw error
    }
    try {
      return await response
    } finally {
      signal?.removeEventListener('abort', onAbort)
    }
  }

  /** Convenience wrapper: calls that expect a value reject on error payloads. */
  async run(request: Omit<SidecarRequest, 'id'>, signal?: AbortSignal): Promise<{ rendered: string; value: Record<string, unknown> }> {
    const response = await this.call(request, signal)
    if (response.error) throw new SidecarCallError(response.error)
    return { rendered: response.rendered ?? '', value: response.value ?? {} }
  }

  async ping(): Promise<boolean> {
    try {
      await this.ensureStarted()
      return true
    } catch {
      return false
    }
  }

  dispose(): void {
    this.fatal = 'disposed'
    this.dropChild()
  }

  private async ensureStarted(): Promise<void> {
    if (this.child !== undefined) return
    this.starting ??= this.start().catch((error) => {
      this.starting = undefined
      throw error
    })
    return this.starting
  }

  private start(): Promise<void> {
    if (!existsSync(this.binaryPath)) {
      this.fatal = `binary missing at ${this.binaryPath} — build with: cargo build --release (in rust_indexer/)`
      return Promise.reject(new Error(this.fatal))
    }
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => {
        this.dropChild()
        reject(new Error(`forge-core did not answer ping within ${BOOT_TIMEOUT_MS}ms`))
      }, BOOT_TIMEOUT_MS)
      const child = spawn(this.binaryPath, [], { stdio: ['pipe', 'pipe', 'pipe'], windowsHide: true }) as ChildProcessWithoutNullStreams
      this.child = child
      child.on('error', (error) => {
        clearTimeout(timer)
        this.dropChild()
        reject(error)
      })
      child.stderr.on('data', (chunk: Buffer) => process.env.DSH_FORGE_NG_DEBUG && process.stderr.write(`[forge-core] ${chunk}`))
      createInterface({ input: child.stdout }).on('line', (line) => this.onLine(line))
      this.call({ method: 'ping' } as SidecarRequest)
        .then(() => { clearTimeout(timer); resolve() })
        .catch((error) => { clearTimeout(timer); this.dropChild(); reject(error) })
    })
  }

  private onLine(line: string): void {
    if (line.trim() === '') return
    let response: SidecarResponse & { id?: number }
    try {
      response = JSON.parse(line)
    } catch {
      return // a malformed line is never worth crashing the stream for
    }
    const entry = this.pending.get(response.id ?? -1)
    if (!entry) return
    clearTimeout(entry.timer)
    this.pending.delete(response.id!)
    entry.resolve(response)
  }

  private dropChild(): void {
    const child = this.child
    this.child = undefined
    if (child === undefined) return
    for (const [, entry] of this.pending) {
      clearTimeout(entry.timer)
      entry.reject(new Error('forge-core restarted; retry the call'))
    }
    this.pending.clear()
    try { child.stdin.end() } catch { /* already dead */ }
    try { child.kill() } catch { /* already dead */ }
  }
}

/** Surface the sidecar's structured error to the model as one actionable line. */
export class SidecarCallError extends Error {
  constructor(readonly detail: SidecarError) {
    super(`${detail.code}: ${detail.message}${detail.recover ? ` — ${detail.recover}` : ''}`)
  }
}

/** The data dir the ledger lives under; sidecar and TS agree on this constant. */
export function forgeDataDir(): string {
  return process.env.DSH_FORGE_DATA_DIR ?? path.join(os.homedir(), '.dsh', 'forge')
}
