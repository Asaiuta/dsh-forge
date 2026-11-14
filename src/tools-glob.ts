/**
 * `ff_glob`: path patterns as a tool of its own, so the built-in `glob` can be
 * hidden instead of paid for twice.
 *
 * The surface has to be a superset of the built-in, or hiding it loses an
 * answer: the host's `glob` takes one pattern and no exclusions, so a pattern
 * list, `!` exclusions, `details` and a byte-bounded page are what a takeover
 * owes back. Matching goes through {@link compileConstraintFilter} — the same
 * compiler `ff_grep` and `path=` already use — so `**`, `?`, `{a,b}` and Windows
 * case-insensitivity mean one thing across the whole surface.
 *
 * The engine is asked one permissive pattern (`**​/*`) and the filter does the
 * real work. That is deliberate: `FinderFinder.glob` takes a single pattern and
 * reports no cursor, so N patterns would be N scans with no way to page them
 * together. One walk, one ordering, one cursor.
 *
 * Size and mtime come from the index, which is why `details` costs nothing —
 * `FileItem` already carries both. They can lag a write by a few seconds; a
 * listing is not the place to pay a stat per row to close that gap.
 */
import path from 'node:path'
import { clampInt, FinderPool, globToRegExp, parseConstraints, workdirOf, type ForgeExec, type ToolFailure } from './core.ts'
import { jsonBytes, outputFit, OUTPUT_CONTENT_BYTES, OUTPUT_PAGE_BYTES } from './output-budget.ts'

export const GLOB_LIMIT_DEFAULT = 200
export const GLOB_LIMIT_MAX = 2000
/** Files one listing may enumerate. Above this the answer is "narrow it", not a slow page. */
const GLOB_MAX_FILES = 200_000

export interface GlobRow {
  path: string
  size?: number
  modified?: string
}

export interface GlobPage {
  items: GlobRow[]
  totalMatched: number
  returned: number
  offset: number
  complete: boolean
  nextCursor?: string
  note?: string
}

interface Cursor {
  /** The query this walk is answering; a continuation may repeat it, never change it. */
  query: string
  rows: GlobRow[]
  offset: number
  expires: number
}

function failure(error: string): ToolFailure {
  return { error }
}
function text(value: string): Array<{ type: 'text'; text: string }> {
  return [{ type: 'text', text: value }]
}
/** Unix seconds → ISO day. A clock time would be noise beside a file listing. */
function isoDay(seconds: number): string {
  return Number.isFinite(seconds) && seconds > 0 ? new Date(seconds * 1000).toISOString().slice(0, 10) : ''
}

/**
 * Relative-path filter from a `glob` pattern list.
 *
 * Reuses {@link parseConstraints} + {@link globToRegExp} rather than a second
 * glob dialect: with only exclusions everything else stays in; with inclusions
 * present a file must match one of them and none of the exclusions.
 */
export function compileGlobList(patterns: readonly string[]): ((rel: string) => boolean) | undefined {
  const { includes, excludes } = parseConstraints(patterns.join('\n'))
  if (includes.length === 0 && excludes.length === 0) return undefined
  const includeRes = includes.map((glob) => globToRegExp(glob))
  const excludeRes = excludes.map((glob) => globToRegExp(glob))
  return (rel: string) => {
    if (excludeRes.some((re) => re.test(rel))) return false
    if (includeRes.length === 0) return true
    return includeRes.some((re) => re.test(rel))
  }
}

/** Every indexed file under the root, as `/`-separated relative paths with index metadata. */
function enumerate(pool: FinderPool, workdir: string, rawPath: string | undefined) {
  return pool.main(workdir).then((lease) => {
    if ('error' in lease) return lease
    const root = rawPath && rawPath.trim() !== '' ? path.resolve(workdir, rawPath.trim()) : lease.basePath
    // `path=` inside the workspace reuses the one index and filters; outside it
    // this refuses rather than silently listing the workspace instead.
    const prefix = path.relative(lease.basePath, root).split(path.sep).join('/')
    if (prefix === '..' || prefix.startsWith('../') || path.isAbsolute(prefix)) {
      lease.release?.()
      return { error: `ff_glob lists the workspace index; ${root} is outside it — use ff_grep path= or ff_find` }
    }
    const files: GlobRow[] = []
    const pageSize = 20_000
    for (let page = 0; page < 50; page++) {
      const result = lease.finder.glob('**/*', { pageSize, pageIndex: page })
      if (!result.ok) { lease.release?.(); return { error: `fff glob failed: ${result.error}` } }
      const items = result.value.items
      if (items.length === 0) break
      for (const item of items) {
        const rel = item.relativePath.split(path.sep).join('/')
        if (prefix === '' || rel === prefix || rel.startsWith(`${prefix}/`)) {
          files.push({ path: rel, size: item.size, modified: isoDay(item.modified) })
        }
      }
      if (files.length >= result.value.totalMatched) break
    }
    lease.release?.()
    return { files, truncated: files.length > GLOB_MAX_FILES }
  })
}

export function createGlobTool(pool: FinderPool) {
  const cursors = new Map<string, Cursor>()
  return {
    name: 'ff_glob',
    description: 'List files by path pattern. pattern takes 1–16 globs and a leading ! excludes; `**` crosses directories, `?` is one character, `{a,b}` is alternation. outputMode=details adds size and last-modified day. Every page respects a byte budget; continue with cursor alone.',
    parameters: {
      pattern: {
        type: 'array',
        required: true,
        items: { type: 'string' },
        description: '1–16 globs relative to path; a leading ! excludes. Example: ["**/*.ts","!**/*.test.ts"].',
      },
      path: { type: 'string', description: 'Directory inside the workspace to list; absolute or workspace-relative, default workspace root.' },
      outputMode: {
        type: 'string',
        enum: ['paths', 'details'],
        description: 'paths (default) returns relative paths; details adds size and last-modified day from the index.',
      },
      sort: {
        type: 'string',
        enum: ['path', 'modified'],
        description: 'path (default) is lexicographic; modified is newest first.',
      },
      limit: { type: 'integer', description: `Rows per page (default ${GLOB_LIMIT_DEFAULT}, max ${GLOB_LIMIT_MAX}); a page also stops at ${OUTPUT_CONTENT_BYTES} rendered bytes.` },
      cursor: { type: 'string', description: 'Previous nextCursor; continue alone so the walk keeps answering the same question.' },
    },
    output: {
      schema: {
        type: 'object',
        additionalProperties: false,
        properties: {
          items: {
            type: 'array',
            required: true,
            items: {
              type: 'object',
              additionalProperties: false,
              properties: {
                path: { type: 'string', required: true },
                size: { type: 'integer' },
                modified: { type: 'string' },
              },
            },
          },
          totalMatched: { type: 'integer', required: true },
          returned: { type: 'integer', required: true },
          offset: { type: 'integer', required: true },
          complete: { type: 'boolean', required: true },
          nextCursor: { type: 'string' },
          note: { type: 'string' },
        },
      },
      render: (args: { outputMode?: string }, value: GlobPage) => {
        const lines: string[] = []
        if (value.note) lines.push(`[${value.note}]`)
        if (value.items.length === 0) lines.push('no files matched')
        else if (args.outputMode === 'details') {
          for (const row of value.items) {
            const bits = [row.size === undefined ? '' : `${row.size}B`, row.modified ?? ''].filter(Boolean)
            lines.push(bits.length > 0 ? `${row.path}  (${bits.join(', ')})` : row.path)
          }
        } else for (const row of value.items) lines.push(row.path)
        if (value.items.length > 0) {
          lines.push(value.complete
            ? `[${value.returned} of ${value.totalMatched} file(s); end of results]`
            : `[${value.offset}-${value.offset + value.returned} of ${value.totalMatched}; continue with the cursor]`)
        }
        return text(lines.join('\n'))
      },
    },
    isConcurrencySafe: () => true,
    async execute(args: Record<string, unknown>, exec: ForgeExec | undefined): Promise<GlobPage | ToolFailure> {
      const workdir = workdirOf(exec)
      const limit = clampInt(args.limit, GLOB_LIMIT_DEFAULT, 1, GLOB_LIMIT_MAX)
      const outputMode = typeof args.outputMode === 'string' && args.outputMode !== '' ? args.outputMode : 'paths'
      if (outputMode !== 'paths' && outputMode !== 'details') return failure('outputMode must be paths or details')
      const sort = typeof args.sort === 'string' && args.sort !== '' ? args.sort : 'path'
      if (sort !== 'path' && sort !== 'modified') return failure('sort must be path or modified')

      for (const [key, state] of cursors) if (state.expires < Date.now()) cursors.delete(key)
      let prior: Cursor | undefined
      if (args.cursor !== undefined) {
        if (typeof args.cursor !== 'string' || args.cursor === '') return failure('cursor must be the nextCursor string')
        prior = cursors.get(args.cursor)
        if (!prior) return failure('unknown/expired glob cursor; restart with pattern')
      }

      const raw = Array.isArray(args.pattern) ? args.pattern : typeof args.pattern === 'string' ? [args.pattern] : []
      const patterns = prior && raw.length === 0
        ? JSON.parse(prior.query).patterns as string[]
        : raw.filter((pattern): pattern is string => typeof pattern === 'string' && pattern.trim() !== '')
      // A continuation may repeat the query it was issued for (models do), but
      // rewriting it would answer a different question under the same cursor.
      if (prior) {
        const stored = JSON.parse(prior.query)
        const changed = ['patterns', 'path', 'outputMode', 'sort'].filter((key) => {
          const given = key === 'patterns' ? (raw.length > 0 ? patterns : undefined) : (args[key] ?? undefined)
          return given !== undefined && JSON.stringify(given) !== JSON.stringify(stored[key])
        })
        if (changed.length > 0) return failure(`cursor answers an earlier query; ${changed.join(', ')} changed. Restart without cursor.`)
      }

      let rows: GlobRow[]
      if (prior) {
        rows = prior.rows
      } else {
        if (patterns.length === 0) return failure('pattern must contain at least one glob')
        if (patterns.length > 16) return failure('pattern accepts at most 16 globs')
        const filter = compileGlobList(patterns)
        if (!filter) return failure('pattern produced no usable glob constraint')
        const listed = await enumerate(pool, workdir, typeof args.path === 'string' ? args.path : undefined)
        if ('error' in listed) return failure(listed.error)
        rows = listed.files.filter((row) => filter(row.path))
        if (listed.truncated) rows = rows.slice(0, GLOB_MAX_FILES)
        rows.sort((a, b) => sort === 'modified'
          ? (b.modified ?? '').localeCompare(a.modified ?? '') || a.path.localeCompare(b.path)
          : a.path.localeCompare(b.path))
      }

      const offset = prior?.offset ?? 0
      const remaining = rows.slice(offset)
      // Render with the same shape the caller will see, so the budget accounts
      // for the detail fields rather than for bare paths.
      const budgetFor = (slice: readonly GlobRow[]) => outputMode === 'details'
        ? slice.map((row) => `${row.path}  (${row.size ?? ''}B, ${row.modified ?? ''})`).join('\n')
        : slice.map((row) => row.path).join('\n')
      // Reserve room for the footer line (range and total), which is part of the
      // rendered page but not of the rows.
      const fit = outputFit(remaining, budgetFor, OUTPUT_CONTENT_BYTES - 96)
      let take = Math.min(limit, fit === 0 && remaining.length > 0 ? 1 : fit)
      // The JSON value travels too (a PTC caller replays it), so it gets its own
      // ceiling: escaped paths cost more than the rendered form.
      const project = (count: number) => outputMode === 'details'
        ? remaining.slice(0, count).map((row) => ({ path: row.path, size: row.size, modified: row.modified }))
        : remaining.slice(0, count).map((row) => ({ path: row.path }))
      while (take > 1 && jsonBytes(project(take)) > OUTPUT_PAGE_BYTES - 256) take--

      const items = project(take)
      const complete = offset + items.length >= rows.length
      const result: GlobPage = { items, totalMatched: rows.length, returned: items.length, offset, complete }
      if (!complete) {
        const nextCursor = `${cursors.size.toString(36)}-${Math.random().toString(36).slice(2, 12)}`
        cursors.set(nextCursor, { query: JSON.stringify({ patterns, path: args.path ?? null, outputMode, sort }), rows, offset: offset + items.length, expires: Date.now() + 30 * 60_000 })
        while (cursors.size > 64) cursors.delete(cursors.keys().next().value!)
        result.nextCursor = nextCursor
      }
      return result
    },
  } as const
}
