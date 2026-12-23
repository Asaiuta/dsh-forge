/**
 * The session-workspace slice the ng shell needs from a tool-execution
 * context (extracted from the old core.ts so src-ng no longer pulls the
 * fff-node chain). Semantics are the old module's, verbatim.
 *
 * @module dsh-forge-ng/exec
 */

import path from 'node:path'

export interface WorkingDirectories {
  ensure(agent: unknown, signal?: AbortSignal): Promise<string>
}

/** Structural slice of the DSH tool-execution context this shell reads. */
export interface ForgeExec {
  verificationIndexer?: Pick<import('../src/sidecar.ts').Sidecar, 'run'>
  projectDiagnostics?: import('./project-diagnostics.ts').ProjectDiagnostics
  /** Resolved once for this invocation through the host's live directory service. */
  cwd?: string
  agent?: {
    id?: string
    ctx?: { get(name: string): unknown }
    session?: { header?: { cwd?: string; id?: string } }
    /** Present on the real host agent; optional here — provenance labels
     * degrade to "session" when absent. */
    options?: { provider?: string; model?: string }
  }
  signal?: AbortSignal
  /** Host-owned capability; revalidates persisted ticket/history targets. */
  authorizeNativePaths?: (files: readonly string[]) => Promise<void>
  prepareNativeWrite?: (files: readonly string[]) => Promise<void>
  withNativeWrite?: <T>(files: readonly string[], operation: () => Promise<T> | T) => Promise<T>
  /** Capture provider versions around the actual file read. */
  beginNativeRead?: (file: string) => Promise<{ path: string; finish: () => Promise<void> }>
}

/** A tool failure returned as a value, never thrown. */
export interface ToolFailure {
  error: string
}

/** Synchronous accessor after the execution guard resolves the live directory. */
export function workdirOf(exec: ForgeExec | undefined): string {
  return exec?.cwd ?? exec?.agent?.session?.header?.cwd ?? process.cwd()
}

export async function resolveWorkdir(exec: ForgeExec | undefined, fallback?: WorkingDirectories): Promise<string> {
  if (exec?.cwd) return exec.cwd
  const scoped = exec?.agent?.ctx?.get('workingDirectory') as WorkingDirectories | undefined
  const service = scoped ?? fallback
  if (exec?.agent && service?.ensure) return path.resolve(await service.ensure(exec.agent, exec.signal))
  if (exec?.agent && !exec.agent.session?.header?.cwd) throw new Error('forge: session working directory is unavailable')
  return path.resolve(workdirOf(exec))
}

/** Hold DSH's provider locks from write-intent validation through publication. */
export async function withNativeWrite<T>(exec: ForgeExec | undefined, files: readonly string[], operation: () => Promise<T> | T): Promise<T> {
  if (exec?.withNativeWrite) return exec.withNativeWrite(files, operation)
  await exec?.prepareNativeWrite?.(files)
  exec?.signal?.throwIfAborted()
  return operation()
}
