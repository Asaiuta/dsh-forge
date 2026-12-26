import { normalizePathKey } from './fs-paths.ts'

const fileLocks = new Map<string, Promise<unknown>>()

/** Serialize mutations on one file across concurrent tool calls. */
export function withFileLock<T>(absPath: string, fn: () => Promise<T> | T): Promise<T> {
  const key = normalizePathKey(absPath)
  const prev = fileLocks.get(key) ?? Promise.resolve()
  const next = prev.then(fn, fn)
  const tail = next.catch(() => {})
  fileLocks.set(key, tail)
  void tail.then(() => {
    if (fileLocks.get(key) === tail) fileLocks.delete(key)
  })
  return next
}
