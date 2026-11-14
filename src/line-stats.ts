import { getBlob, type LedgerNode, type StorePaths } from './ledger.ts'

export interface LineStats { added: number; deleted: number; unavailable: number }
export const emptyLineStats = (): LineStats => ({ added: 0, deleted: 0, unavailable: 0 })
export function addLineStats(total: LineStats, value: LineStats) {
  total.added += value.added; total.deleted += value.deleted; total.unavailable += value.unavailable
}
/** Exact textual LCS under the existing work budget; unavailable is never counted as zero changes. */
export function nodeLineStats(store: StorePaths, node: Pick<LedgerNode, 'before' | 'after'>): LineStats {
  const before = node.before === null ? null : getBlob(store, node.before), after = node.after === null ? null : getBlob(store, node.after)
  if (node.before !== null && before === null || node.after !== null && after === null || before?.includes(0) || after?.includes(0)) return { added: 0, deleted: 0, unavailable: 1 }
  const lines = (buffer: Buffer | null) => {
    if (!buffer?.length) return []
    const result = buffer.toString('utf8').replace(/\r\n?/g, '\n').split('\n')
    if (result.at(-1) === '') result.pop()
    return result
  }
  let a = lines(before), b = lines(after), start = 0
  while (start < a.length && start < b.length && a[start] === b[start]) start++
  a = a.slice(start); b = b.slice(start)
  while (a.length && b.length && a.at(-1) === b.at(-1)) { a.pop(); b.pop() }
  if (a.length * b.length > 1_000_000) return { added: 0, deleted: 0, unavailable: 1 }
  const row = new Uint32Array(b.length + 1)
  for (const x of a) {
    let diagonal = 0
    for (let j = 1; j <= b.length; j++) { const old = row[j]; row[j] = x === b[j - 1] ? diagonal + 1 : Math.max(row[j], row[j - 1]); diagonal = old }
  }
  return { added: b.length - row[b.length], deleted: a.length - row[b.length], unavailable: 0 }
}
