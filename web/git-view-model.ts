import type { GitReview } from '../shared/contracts.ts'

/** Validate the wire result before it reaches rendering or the review cache. */
export function readReviewResponse(payload: unknown, expected: Pick<GitReview, 'path' | 'scope' | 'context'>): GitReview {
  const body = payload !== null && typeof payload === 'object' ? payload as Record<string, unknown> : null
  const value = body?.review
  if (value === undefined && body?.diff !== undefined) {
    throw new Error('Git 后端尚未更新，请重载 dsh-forge 插件或重启 DSH 后重试。')
  }
  if (value === null || typeof value !== 'object') throw new Error('Git 差异响应格式不完整，请重试。')
  const review = value as Partial<GitReview>
  if (typeof review.patch !== 'string' || typeof review.identity !== 'string' || !review.identity || review.complete !== true) {
    throw new Error('Git 差异响应格式不完整，请重试。')
  }
  if (review.path !== expected.path || review.scope !== expected.scope || review.context !== expected.context) {
    throw new Error('Git 差异响应与所选文件或比较范围不一致，请重试。')
  }
  return review as GitReview
}

/** Linear patch projection. No alignment or syntax analysis runs over whole files. */
export interface PatchRow {
  kind: 'hunk' | 'same' | 'add' | 'del' | 'note'
  text: string
  oldNo?: number
  newNo?: number
}
export function parsePatch(patch: string) {
  const rows: PatchRow[] = [], metadata: string[] = []
  let oldNo = 0, newNo = 0, oldLeft = 0, newLeft = 0
  let added = 0, removed = 0
  for (const line of patch.split('\n')) {
    const hunk = /^@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@/.exec(line)
    if (hunk) {
      oldNo = Number(hunk[1]); newNo = Number(hunk[3]); oldLeft = Number(hunk[2] ?? 1); newLeft = Number(hunk[4] ?? 1)
      rows.push({ kind: 'hunk', text: line }); continue
    }
    if (line.startsWith('\\ No newline')) { rows.push({ kind: 'note', text: '文件末尾无换行' }); continue }
    if (oldLeft || newLeft) {
      if (line[0] === ' ') { rows.push({ kind: 'same', text: line.slice(1), oldNo: oldNo++, newNo: newNo++ }); oldLeft--; newLeft-- }
      else if (line[0] === '-') { rows.push({ kind: 'del', text: line.slice(1), oldNo: oldNo++ }); oldLeft--; removed++ }
      else if (line[0] === '+') { rows.push({ kind: 'add', text: line.slice(1), newNo: newNo++ }); newLeft--; added++ }
      continue
    }
    if (/^(Binary files|old mode|new mode|new file mode|deleted file mode|rename from|rename to|similarity index)/.test(line)) metadata.push(line)
  }
  return { rows, metadata, added, removed }
}

export interface SplitRow { kind: PatchRow['kind']; left?: PatchRow; right?: PatchRow; text?: string }
export function splitRows(rows: PatchRow[]): SplitRow[] {
  const result: SplitRow[] = []
  let i = 0
  while (i < rows.length) {
    const row = rows[i]!
    if (row.kind === 'same') { result.push({ kind: 'same', left: row, right: row }); i++; continue }
    if (row.kind === 'hunk' || row.kind === 'note') { result.push({ kind: row.kind, text: row.text }); i++; continue }
    const left: PatchRow[] = [], right: PatchRow[] = []
    while (rows[i]?.kind === 'del') left.push(rows[i++]!)
    while (rows[i]?.kind === 'add') right.push(rows[i++]!)
    for (let n = 0; n < Math.max(left.length, right.length); n++) result.push({ kind: 'add', left: left[n], right: right[n] })
  }
  return result
}

export function rowWindow(count: number, rowHeight: number, scrollTop: number, height: number, overscan = 8) {
  const start = Math.max(0, Math.min(Math.max(0, count - 1), Math.floor(scrollTop / rowHeight) - overscan))
  const end = Math.min(count, Math.max(start, Math.ceil((scrollTop + height) / rowHeight) + overscan))
  return { start, end, before: start * rowHeight, after: (count - end) * rowHeight }
}
