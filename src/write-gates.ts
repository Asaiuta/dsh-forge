/**
 * Host write/lock primitives extracted from core.ts so the http/ledger chain
 * (and the ng shell) does not pull the fff finder into its bundle. Bodies are
 * verbatim from the old module; core.ts re-exports them for its remaining
 * consumers.
 *
 * @module dsh-forge/write-gates
 */
import path from 'node:path'

/** Structural slice of the DSH tool-execution context (see core.ts ForgeExec). */
export interface ForgeExec {
  agent?: {
    ctx?: { get(name: string): unknown }
    session?: { header?: { cwd?: string; id?: string } }
    options?: { provider?: string; model?: string }
  }
  signal?: AbortSignal
  authorizeNativePaths?: (files: readonly string[]) => Promise<void>
  prepareNativeWrite?: (files: readonly string[]) => Promise<void>
  withNativeWrite?: <T>(files: readonly string[], operation: () => Promise<T> | T) => Promise<T>
  beginNativeRead?: (file: string) => Promise<{ path: string; finish: () => Promise<void> }>
}

/** A tool failure returned as a value, never thrown. */
export interface ToolFailure {
  error: string
}

/** Same resolution the built-in fs-search tools use. */
export function workdirOf(exec: ForgeExec | undefined): string {
  return exec?.agent?.session?.header?.cwd ?? process.cwd()
}

/** Hold DSH's provider locks from write-intent validation through publication. */
export async function withNativeWrite<T>(exec: ForgeExec | undefined, files: readonly string[], operation: () => Promise<T> | T): Promise<T> {
  if (exec?.withNativeWrite) return exec.withNativeWrite(files, operation)
  await exec?.prepareNativeWrite?.(files)
  exec?.signal?.throwIfAborted()
  return operation()
}

// ---------------------------------------------------------------------------
// Per-file write lock (same-file edit serialization)
// ---------------------------------------------------------------------------

const fileLocks = new Map<string, Promise<unknown>>()

/** Serialize mutations on one file across concurrent tool calls. */
export function withFileLock<T>(absPath: string, fn: () => Promise<T> | T): Promise<T> {
  const key = path.resolve(absPath).toLowerCase()
  const prev = fileLocks.get(key) ?? Promise.resolve()
  const next = prev.then(fn, fn)
  const tail = next.catch(() => {})
  fileLocks.set(key, tail)
  void tail.then(() => {
    if (fileLocks.get(key) === tail) fileLocks.delete(key)
  })
  return next
}

/** Stable order prevents deadlocks when a batch spans several files. */
export function withFileLocks<T>(paths: string[], fn: () => Promise<T> | T): Promise<T> {
  const keys = [...new Set(paths.map(p => path.resolve(p).toLowerCase()))].sort()
  const lock = (index: number): Promise<T> => index === keys.length
    ? Promise.resolve().then(fn)
    : withFileLock(keys[index], () => lock(index + 1))
  return lock(0)
}

/**
 * Read a file through the host's observation channel before any write.
 *
 * DSH's write-intent policy refuses a mutation whose target this session has
 * not observed (`fs/observed`); `finish()` publishes the version the write is
 * then checked against (moved verbatim from core.ts with its consumer).
 */
export async function observedRead<T>(
  exec: ForgeExec | undefined,
  file: string,
  read: (path: string) => T | Promise<T>,
): Promise<T> {
  if (!exec?.beginNativeRead) return read(file)
  const observed = await exec.beginNativeRead(file)
  const value = await read(observed.path)
  await observed.finish()
  return value
}
