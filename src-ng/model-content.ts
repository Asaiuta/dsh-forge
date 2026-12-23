/** Presentation only. Keep host values, source content and edit fences intact. */
import { workdirOf, type ForgeExec } from './exec.ts'
import { parseQueryDsl, type QueryStep } from './query-dsl.ts'
import { revisionRefs, type RevisionRefs } from './revision-refs.ts'

type Row = Record<string, any>
const label = (s: string) => /[\r\n\t\x00-\x1f]/.test(s) ? JSON.stringify(s) : s
const line = (s: string) => /[\r\n]/.test(s) ? JSON.stringify(s) : s

function readText(value: Row, original: string, refs: RevisionRefs): string | undefined {
  const rows: Row[] = value.items
  if (!rows.length || rows.some(r => r.error || typeof r.path !== 'string' || typeof r.text !== 'string'
    || !/^[a-f0-9]{64}$/.test(r.revision))) return
  if (original.startsWith('[batch ') && value.failed === 0) {
    // Replace only a header whose exact position can be derived from the
    // structured fragments. Source lines can themselves look like receipts.
    const [head] = original.split('\n', 1)
    const parts = rows.map(r => `${r.path} L${r.startLine}-${r.endLine} [${r.offset}:${r.end}/${r.total}]\n[revision=${r.revision}]\n${r.text}`)
    if ([head, ...parts].join('\n') !== original) return
    return [head!.replace(/, snapshot=[a-f0-9]{64}\]$/, ']'), ...rows.map(r => {
      const range = r.complete && !r.offset ? '' : ` [${r.offset}:${r.end}/${r.total}]`
      return `${label(r.path)} L${r.startLine}-${r.endLine}${range} revision=${refs.issue(r.path, r.revision)}\n${r.text}`
    })].join('\n')
  }
  const r = rows[0]!
  const suffix = `[revision=${r.revision}]`
  if (rows.length === 1 && original.endsWith(suffix)) {
    // Match the entire text envelope before shortening it. A source line may
    // itself contain a footer, </content> or a revision that looks genuine.
    if (value.complete && r.complete && !value.notes?.length && !value.nextCursor && !r.nextCursor && value.nextOffset == null && r.nextOffset == null
      && !value.displayTruncated && !r.displayTruncated && !r.capped && r.startLine && r.endLine && r.fileLines) {
      const range = `${r.startLine}-${r.endLine}`
      const footer = r.symbol ? `Symbol ${r.symbol}: lines ${range} of ${r.fileLines}.`
        : r.eof ? `End of file - total ${r.fileLines} lines` : `Requested lines ${range} of ${r.fileLines}.`
      const numbered = r.text.split('\n').map((s: string, i: number) => `${r.startLine + i}: ${s}`).join('\n')
      const expected = `<path>${r.path}</path>\n<type>file</type>\n<content>\n${numbered}\n\n(${footer})\n</content>\n${suffix}`
      if (original === expected) {
        const name = label(r.path) + (r.symbol ? '#' + label(r.symbol) : '')
        return `${name} L${range}/${r.fileLines}${r.eof ? ' EOF' : ''} [revision=${refs.issue(r.path, r.revision)}]\n<content>\n${numbered}\n</content>`
      }
    }
    return original.slice(0, -suffix.length) + `[revision=${refs.issue(r.path, r.revision)}]`
  }
}

function completePage(value: Row, source: Row): boolean {
  return value.complete === true && source.complete !== false && source.scanComplete === true && source.pageComplete === true
    && !source.displayTruncated && !source.nextCursor && source.nextOffset == null && !Object.keys(source.skipReasons ?? {}).length
    && !value.displayTruncated && !value.nextCursor && value.nextOffset == null
}

const hitFields = new Set(['path', 'line', 'col', 'text', 'context', 'endLine', 'endCol', 'textClipped'])

function searchText(value: Row, source: Row, steps: QueryStep[]): string | undefined {
  const out: string[] = []
  const total = source.matchedObserved ?? source.totalMatched
  if (!Number.isInteger(total) || !Number.isInteger(source.filesMatched) || value.notes.some((n: unknown) => typeof n !== 'string')) return
  const notes = value.notes.filter((n: unknown) => n !== `${total} match(es) in ${source.filesMatched} file(s)`)
  const complete = completePage(value, source)
  const scoped = steps.some(s => s.args?.cursor || ['filter', 'distinct', 'limit', 'top'].includes(s.op))
  const single = value.items[0]
  if (complete && !scoped && !notes.length) {
    if (source.op === 'files' && source.mode === 'glob' && value.items.length === total
      && value.items.every((r: Row) => typeof r.path === 'string' && Object.keys(r).length === 1)) {
      return [...value.items.map((r: Row) => label(r.path)), `[${total} files · complete]`].join('\n')
    }
    if (value.items.length === 1 && total === 1 && source.filesMatched === 1 && source.mode === 'plain' && source.caseMode
      && typeof single.path === 'string' && single.line && Number.isInteger(single.col) && typeof single.text === 'string'
      && Object.keys(single).every(k => ['path', 'line', 'col', 'text'].includes(k))) {
      return `${label(single.path)}:${single.line}:${single.col} ${line(single.text)}\n[${source.caseMode} complete]`
    }
  }
  let previous: string | undefined
  const shown = new Map<number, string>()
  for (const row of value.items) {
    if (row.summary === true && source.outputMode === 'summary' && steps.length === 1) continue
    if (typeof row.path !== 'string') return
    const file = label(row.path)
    if (!row.line) {
      if (row.count !== undefined && Object.keys(row).length === 2) out.push(`${row.count}  ${file}`)
      else if (row.match !== undefined && row.score !== undefined && Object.keys(row).length === 3) out.push(`${file}  ${row.match} ${row.score}`)
      else if (Object.keys(row).length === 1) out.push(file)
      else return
      continue
    }
    if (!Object.keys(row).every(k => hitFields.has(k)) || (row.endLine === undefined) !== (row.endCol === undefined)) return
    if (previous !== row.path) { out.push(file); previous = row.path; shown.clear() }
    if (row.context && !Array.isArray(row.context)) return
    const context = (row.context ?? []) as Row[]
    const addContext = (ctx: Row) => {
      if (shown.get(ctx.line) === ctx.text) return
      out.push(`  ${ctx.line} | ${line(ctx.text)}`)
      shown.set(ctx.line, ctx.text)
    }
    for (const ctx of context) if (ctx.line < row.line) addContext(ctx)
    const end = row.endLine === undefined ? '' : `-${row.endLine}:${row.endCol}`
    const col = row.col === undefined ? '' : `:${row.col}`
    out.push(`  ${row.line}${col}${end}${row.textClipped ? ' [clipped]' : ''}${row.text === undefined ? '' : '  ' + line(row.text)}`)
    shown.set(row.line, row.text)
    for (const ctx of context) if (ctx.line > (row.endLine ?? row.line)) addContext(ctx)
  }
  const flags = [complete && source.mode === 'plain' ? '' : source.mode, source.caseMode,
    scoped ? `scoped rows=${value.count}` : '', source.scanComplete === false ? 'scan incomplete' : '',
    source.displayTruncated || value.displayTruncated ? 'display truncated' : '', source.pageComplete === false ? 'page incomplete' : '',
    complete ? 'complete' : 'incomplete']
  for (const key of ['nextCursor', 'nextOffset']) {
    const next = source[key] ?? value[key]
    if (next != null) flags.push(key + '=' + next)
  }
  if (source.skipReasons && Object.keys(source.skipReasons).length) flags.push('skipped=' + JSON.stringify(source.skipReasons))
  out.push(`[${source.scanComplete === false ? 'at least ' : ''}${total} matches in ${source.filesMatched} files · ${flags.filter(Boolean).join(' · ')}]`)
  return [...out, ...notes].join('\n')
}

function symbolsText(value: Row, source: Row, refs: RevisionRefs): string | undefined {
  const out: string[] = []
  let prior = ''
  for (const r of value.items) {
    if (!r.path || !r.revision || !r.startLine || !r.kind) return
    const key = `${label(r.path)} revision=${refs.issue(r.path, r.revision)}`
    if (key !== prior) { out.push(key); prior = key }
    const location = r.column ? `${r.startLine}:${r.column}` : `${r.startLine}-${r.endLine}`
    out.push('  ' + [location, r.kind, r.qualifiedName ?? r.name ?? r.matchedName, r.evidence, r.confidence,
      r.importRelation, r.importLine ? 'import@' + r.importLine : '', r.matchScore === undefined ? '' : 'score=' + r.matchScore,
      line(r.signature ?? r.text ?? '')].filter(Boolean).join(' '))
  }
  out.push('[' + [`${value.count}/${source.total}`, value.complete ? 'complete' : 'incomplete',
    source.semanticComplete === false ? 'static candidates only' : '', source.nextCursor ? 'nextCursor=' + source.nextCursor : ''].filter(Boolean).join(' · ') + ']')
  if (source.scanComplete === false) out.push(JSON.stringify(source.coverage))
  return [...out, ...value.notes].join('\n')
}

const outlineScanNote = '1 supported source file(s) scanned; pages retain this scan and its revisions; restart after edits'

function outlineText(value: Row, refs: RevisionRefs, full: boolean): string | undefined {
  const lines: string[] = []
  let prior = ''
  for (const r of value.items) {
    if (!r.path || !r.revision || !r.kind || !r.qualifiedName || !r.startLine || !r.endLine) return
    const header = label(r.path) + ' revision=' + refs.issue(r.path, r.revision)
    if (prior !== header) { lines.push(header); prior = header }
    const range = r.startLine === r.endLine ? r.startLine : r.startLine + '-' + r.endLine
    const evidence = r.evidence === 'definition' ? '' : ' ' + r.evidence + ' ' + (r.confidence ?? '')
    const signature = r.signature?.trim()
    lines.push(`${range} ${r.kind} ${label(r.qualifiedName)}${evidence}` + (signature ? '  ' + line(signature) : ''))
  }
  const flags = [full ? 'full' : 'summary', value.count, value.complete ? 'complete' : 'incomplete']
  for (const s of value.sources) {
    if (s.semanticComplete === false) flags.push('static candidates only')
    if (s.nextCursor) flags.push(`${s.path ? label(s.path) + ' ' : ''}nextCursor=${s.nextCursor}`)
    if (s.scanComplete === false || s.displayTruncated || s.pageComplete === false || s.skipReasons && Object.keys(s.skipReasons).length) {
      lines.push(JSON.stringify(s.coverage ?? s))
    }
  }
  lines.push('[' + flags.join(' · ') + ']')
  const notes = value.notes.filter((n: unknown) => n !== outlineScanNote || !value.complete)
  return [...lines, ...new Set(notes)].join('\n')
}

/** Display the selected columns once, in query order. Retain the full source
 * evidence for partial scans and projections with missing or nested fields. */
function outlineProjection(value: Row, source: Row, fields: string[]): string | undefined {
  const coverage = source.coverage
  if (!completePage(value, source) || !source.complete || source.semanticComplete === false || !coverage?.scanComplete
    || coverage.heuristic || coverage.parseErrors || coverage.skippedFiles || coverage.walkErrors || coverage.walkTruncated
    || coverage.moduleLimitHit || coverage.nodeLimitFiles || !fields.length || new Set(fields).size !== fields.length) return
  const rows: Row[] = value.items
  if (!rows.length || rows.some(r => Object.keys(r).length !== fields.length || !fields.every(k => Object.hasOwn(r, k)))) return
  return [JSON.stringify(fields), ...rows.map(r => JSON.stringify(fields.map(k => r[k]))),
    `[${coverage.detail} ${value.count}/${source.total} complete]`, ...value.notes.filter((n: unknown) => n !== outlineScanNote)].join('\n')
}

/** Only simplify metadata for complete sources. A reduction of a cursor page
 * is a count of that page, even when the cursor just reached its last row. */
function tableText(value: Row, steps: QueryStep[]): string | undefined {
  const rows: Row[] = value.items
  const source = value.sources[0]
  const directCount = steps.length === 2 && steps[1]?.op === 'count' && value.sources.length === 1
    && !steps[0]?.args?.cursor && !steps[0]?.args?.offset && completePage(value, source)
  const flags: string[] = [value.complete ? 'complete' : 'incomplete']
  const notes = new Set<string>(value.notes)
  for (const s of value.sources) {
    if (s.scanComplete === false || s.pageComplete === false || s.complete === false || s.nextCursor || s.nextOffset != null
      || s.displayTruncated || s.truncated || s.bridgeFactsTruncated || s.depthLimited || s.joinRight
      || s.skipReasons && Object.keys(s.skipReasons).length || s.bridgeGroups?.length || s.skipped?.length) {
      flags.push(JSON.stringify(s))
      continue
    }
    if (s.semanticComplete === false) flags.push('static candidates only')
    if (s.stats?.scanned != null) flags.push('scanned=' + s.stats.scanned)
    if (s.unresolvedEdges) flags.push('unresolvedEdges=' + s.unresolvedEdges)
    if (s.maxDepth) flags.push('maxDepth=' + s.maxDepth)
    if (s.op === 'search' && s.filesMatched != null) {
      notes.delete(`${s.totalMatched} match(es) in ${s.filesMatched} file(s)`)
      if (directCount && s.outputMode === 'summary' && rows[0]?.count === s.totalMatched) {
        return [`${s.totalMatched} matches · ${s.filesMatched} files · complete`, ...notes].join('\n')
      }
      flags.push(`${s.totalMatched} matches in ${s.filesMatched} files`)
    }
    if (directCount && s.op === 'files' && rows[0]?.count === s.totalMatched) {
      return [`${s.totalMatched} files · complete`, ...notes].join('\n')
    }
  }
  const lines: string[] = []
  const key = Object.keys(rows[0] ?? {}).find(k => k !== 'count')
  if (rows.length && rows.every(r => typeof r.path === 'string' && Object.keys(r).length === 1)) {
    lines.push(...rows.map(r => label(r.path)))
  } else if (key && rows.every(r => Object.hasOwn(r, key) && typeof r.count === 'number' && Object.keys(r).length === 2)) {
    lines.push('count  ' + label(key), ...rows.map(r => r.count + '  ' + (key === 'path' && typeof r.path === 'string' ? label(r.path) : JSON.stringify(r[key]))))
  } else if (rows.length === 1 && typeof rows[0]?.count === 'number' && Object.keys(rows[0]).length === 1) {
    lines.push('count=' + rows[0].count)
  } else if (rows.length && rows.every(r => Number.isInteger(r.batch) && Array.isArray(r.files) && typeof r.reason === 'string') && steps.length === 1 && source.op === 'history') {
    for (const r of rows) {
      const origin = [label(r.actor)]
      if (r.dsh?.agentName && r.dsh.agentName !== r.actor) origin.push('agent=' + label(r.dsh.agentName))
      if (r.dsh?.parentAgentName) origin.push('parent=' + label(r.dsh.parentAgentName))
      if (r.dsh?.teamId) origin.push('team=' + label(r.dsh.teamId))
      if (r.dsh?.task?.id) origin.push('task=' + label(r.dsh.task.id))
      lines.push(`#${r.batch} ${new Date(r.ts).toISOString()} ${r.kind} ${origin.join(' ')}${r.reverted ? ' reverts #' + r.reverted : ''} ${line(r.reason)}`,
        '  ' + r.files.map(label).join(', '))
    }
  } else if (rows.length > 1 && rows.every(r => Object.keys(r).join('\0') === Object.keys(rows[0]!).join('\0'))) {
    lines.push(JSON.stringify(Object.keys(rows[0]!)), ...rows.map(r => JSON.stringify(Object.values(r))))
  } else lines.push(...rows.map(r => JSON.stringify(r)))
  if (steps.some(s => s.args?.cursor || s.args?.limit || s.args?.offset || s.op === 'limit' || s.op === 'top')) flags.push('scoped result')
  return [...lines, '[' + [value.count + ' rows', ...new Set(flags)].join(' · ') + ']', ...notes].join('\n')
}

function previewText(edit: Row, diff: Row, notes: unknown[], files: Row[], refs: RevisionRefs): string | undefined {
  if (!Array.isArray(diff?.hunks) || !Array.isArray(files)) return
  const head = `[status=${edit.status} written=false] ${edit.wouldApply ?? edit.count} steps, ${files.length} files`
  const out = [head + (edit.capsuleId ? `. Capsule expires in 15 minutes. Commit once with forge_edit {capsuleId:"${edit.capsuleId}",reason}.` : '. No capsule issued.')]
  if (edit.skipped) out.push(`Skipped ${edit.skipped} steps`)
  const byPath = new Map(files.map(f => [f.path, f]))
  for (const file of files) {
    const related = diff.hunks.filter((h: Row) => h.path === file.path)
    out.push(`${label(file.path)} revision=${refs.issue(file.path, file.revision)}${file.created ? ' [create]' : ''}${file.changed === false ? ' [unchanged]' : ''}`)
    for (const hunk of related) {
      out.push(hunk.header)
      for (const part of hunk.lines) out.push(part.kind + part.text)
    }
  }
  if (diff.hunks.some((h: Row) => !byPath.has(h.path))) return
  if (!diff.complete) out.push(`[Incomplete preview · ${diff.hunks.length}/${diff.total} hunks. Narrow the selection before committing.]`)
  for (const note of notes) if (!String(note).startsWith('A one-time 15-minute')) out.push(String(note))
  return out.join('\n')
}

function literalReport(report: Row): string | undefined {
  const match = /^(\d+) literal occurrence(?:\(s\))? replaced$/.exec(report.reason ?? '')
  if (!match || report.op !== 'target' || report.status !== 'applied'
    || !Object.keys(report).every(k => ['index', 'op', 'status', 'symbol', 'originalRange', 'newRange', 'reason'].includes(k))) return
  const location = (range?: Row) => !range ? '' : ` L${range.start}${range.start === range.end ? '' : '-' + range.end}`
  const before = location(report.originalRange), after = location(report.newRange)
  return `step ${report.index}${report.symbol ? ' ' + label(report.symbol) : ''} ${match[1]} replaced${before}${after && after !== before ? ' ->' + after : ''}`
}

function editText(edit: Row, refs: RevisionRefs, extra: unknown[] = []): string | undefined {
  if (['staged', 'preview'].includes(edit.status)) return previewText(edit, edit.diff, edit.notes ?? [], edit.files, refs)
  if (edit.status !== 'ok' || edit.written !== true || !edit.batch || !Array.isArray(edit.files) || edit.diff || edit.hunks
    || edit.reason || edit.diagnostics?.length) return
  const out = [`[status=ok written=true] batch #${edit.batch} · ${edit.applied} applied${edit.skipped ? ' · ' + edit.skipped + ' skipped' : ''}`]
  if (edit.matched != null) out[0] += ` · ${edit.matched} matches in ${edit.filesMatched} files`
  for (const file of edit.files) {
    if (!file.path || !file.revision) return
    out.push(`${label(file.path)} revision=${refs.issue(file.path, file.revision)}${file.created ? ' [created]' : ''}${file.changed === false ? ' [unchanged]' : ''}`)
  }
  for (const r of edit.reports ?? []) {
    if (r.status !== 'applied' || r.reason || r.drift || r.indentShifted || r.anchorsPreserved) {
      out.push(literalReport(r) ?? JSON.stringify(r))
    }
  }
  return [...out, ...new Set([...(edit.notes ?? []), ...extra])].join('\n')
}

/** A failed or oversized projection must never change an operation's outcome. */
export function modelContent(tool: string, args: Row, value: Row, exec: ForgeExec | undefined, original: string): string {
  if (!exec?.agent?.session || !original) return original
  try {
    const refs = revisionRefs(exec.agent, workdirOf(exec))
    let compact: string | undefined
    if (tool === 'forge_edit' || tool === 'forge_resolve') {
      if (args.receipt !== 'diff') compact = editText(value, refs)
    } else if (tool === 'forge_query' && Array.isArray(value.items) && value.sources?.length) {
      const source = value.sources[0]
      const last = value.sources.at(-1)
      const steps = parseQueryDsl(args.query)
      if (last.op === 'stageEdit') {
        if (last.direct && value.complete) compact = editText(value.items[0], refs, value.notes)
        else if (last.capsuleId && value.complete) compact = previewText(value.items[0], last.preview, value.notes, last.revisions, refs)
      } else if (steps.length === 1 && source.op === 'read') compact = readText(value, original, refs)
      else if (steps.at(-1)?.op === 'outline' || steps.length === 1 && source.coverage?.view === 'outline') {
        compact = outlineText(value, refs, steps.at(-1)?.args?.detail === 'full')
      } else if (steps.length === 1 && ['symbols', 'refs'].includes(source.op)) {
        compact = symbolsText(value, source, refs)
      } else if (value.sources.length === 1 && ['search', 'files'].includes(source.op)
        && steps.slice(1).every(s => ['project', 'filter', 'sortBy', 'distinct', 'top', 'limit'].includes(s.op))) {
        compact = searchText(value, source, steps)
      } else if (value.sources.length === 1 && source.op === 'outline' && steps.at(-1)?.op === 'project'
        && steps.every(s => ['outline', 'filter', 'project', 'sortBy'].includes(s.op)) && !steps[0]?.args?.cursor) {
        compact = outlineProjection(value, source, steps.at(-1)?.fields ?? [])
      } else if (['graph', 'bridges', 'history'].includes(source.op)
        || ['search', 'files', 'symbols', 'refs', 'outline'].includes(source.op) && steps.some(s => ['groupBy', 'count', 'aggregate'].includes(s.op))) {
        compact = tableText(value, steps)
      }
    }
    if (compact && Buffer.byteLength(compact) < Buffer.byteLength(original)) return compact
  } catch { /* Preserve the sidecar's complete original rendering. */ }
  return original
}
