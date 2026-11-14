/**
 * Query→file memory for the ledger→search feedback loop (searches learn which
 * files matter; edits replay the pair). Extracted from core.ts so the http
 * chain does not pull the fff finder; core.ts re-exports for its consumers.
 *
 * @module dsh-forge/query-memory
 */
import path from 'node:path'

const queryMemory = new Map<string, { query: string; ts: number }>()
const QUERY_MEMORY_MAX = 200

/** Record the most recent (query, file) pair; LRU-bounded. */
export function noteQueryHit(absPath: string, query: string): void {
  const key = path.resolve(absPath).toLowerCase()
  queryMemory.delete(key)
  queryMemory.set(key, { query, ts: Date.now() })
  if (queryMemory.size > QUERY_MEMORY_MAX) {
    const first = queryMemory.keys().next().value
    if (first !== undefined) queryMemory.delete(first)
  }
}

/** The query that last surfaced this file, or null. */
export function takeQueryFor(absPath: string): string | null {
  const key = path.resolve(absPath).toLowerCase()
  return queryMemory.get(key)?.query ?? null
}
