/**
 * dsh-forge-ng tool factories: focused resident tools over the forge-core
 * sidecar (docs/ng-rewrite-spec.md §1). The Rust engine owns semantics and
 * byte budgets; each factory only declares a lean schema, forwards the call,
 * and hands the sidecar's rendered text to the model through a WeakMap —
 * the value channel stays a structural core with no rendered copy.
 *
 * @module dsh-forge-ng/tools
 */
import type { ParameterSchemaSpec, ValueSchemaSpec } from '@deepseek-ai/dsh-tools'
import path from 'node:path'
import { workdirOf, type ForgeExec, type ToolFailure } from './exec.ts'
import { Sidecar, SidecarCallError } from './sidecar.ts'
import { runRequest } from './requests.ts'
import type { DshLedgerServices } from './ledger-origin.ts'
import { EDIT_OUTPUT_SCHEMA, createEditTool, createEditLinesTool, createEditSymbolTool } from './tools-edit.ts'
export { createEditTool, createEditLinesTool, createEditSymbolTool }

/** Rendered text travels beside the value via WeakMap, never inside it. */
const renderedByValue = new WeakMap<object, string>()

function sidecarText(rendered: string): Array<{ type: 'text'; text: string }> {
  return [{ type: 'text', text: rendered }]
}

/** One value object per call, tagged with its rendered form. */
function withRendered<T extends Record<string, unknown>>(rendered: string, value: T): T {
  renderedByValue.set(value, rendered)
  return value
}

function renderStored(_args: unknown, value: Record<string, unknown>): Array<{ type: 'text'; text: string }> {
  return sidecarText(renderedByValue.get(value) ?? JSON.stringify(value))
}

function failure(error: string): ToolFailure {
  return { error }
}

interface ExecProps {
  workdirOf(exec: ForgeExec | undefined): string
}

const LIMIT = { default: 100, max: 500 } as const

// ---------------------------------------------------------------------------
// forge_search — name | path | content in one surface
// ---------------------------------------------------------------------------

const SEARCH_PARAMETERS: ParameterSchemaSpec = {
  what: { type: 'string', required: true, enum: ['name', 'path', 'content'], description: 'name=fuzzy filename; path=glob; content=matching text.' },
  pattern: { type: 'string', description: 'Query or glob. Path mode accepts ! exclusions; content OR terms belong in patterns.' },
  patterns: { type: 'array', items: { type: 'string' }, description: 'Content only: 2-16 literal OR terms; use instead of pattern.' },
  mode: { type: 'string', enum: ['auto', 'fuzzy', 'plain', 'regex'], description: 'Content only: auto/fuzzy/plain/regex; plain is literal; regex is case-sensitive unless (?i).' },
  path: { type: 'string', description: 'Workspace-relative or absolute search root; default workspace.' },
  glob: { type: 'array', items: { type: 'string' }, description: 'Relative path filters after path; ! excludes.' },
  multiline: { type: 'boolean', description: 'Content + plain/regex only; cross-line matching. Default false; regex dot spans lines with (?s).' },
  beforeContext: { type: 'integer', description: 'Optional context for content results: 0-20 lines before each hit.' },
  afterContext: { type: 'integer', description: 'Optional context for content results: 0-20 lines after each hit.' },
  outputMode: { type: 'string', enum: ['content', 'files_with_matches', 'count', 'summary'], description: 'files_with_matches, count and summary locate; content returns matching lines.' },
  limit: { type: 'integer', description: `Hits/page: default ${LIMIT.default}, max ${LIMIT.max}; rendered cap 32 KiB.` },
  cursor: { type: 'string', description: 'Continue from nextCursor with the same query.' },
}

const SEARCH_ITEM_SCHEMA = {
  type: 'object',
  additionalProperties: false,
  properties: {
    path: { type: 'string', required: true },
    line: { type: 'integer' },
    col: { type: 'integer' },
    endLine: { type: 'integer' },
    endCol: { type: 'integer' },
    textClipped: { type: 'boolean' },
    text: { type: 'string' },
    score: { type: 'number' },
    frecency: { type: 'number' },
    match: { type: 'string' },
    context: { type: 'array', items: { type: 'object', additionalProperties: true } },
  },
} as const

export function createSearchTool(sidecar: Sidecar, _execProps: ExecProps) {
  return {
    name: 'forge_search',
    description: 'Search filenames, paths or contents. Use cursor for more pages; scanComplete=false means totals are lower bounds.',
    parameters: SEARCH_PARAMETERS,
    hygiene: {
      zeroMeansAbsent: ['limit'],
      keepEmptyWhen: (args: Record<string, unknown>) => args.multiline === true ? ['pattern'] : [],
    },
    output: {
      schema: {
        type: 'object',
        additionalProperties: false,
        properties: {
          items: { type: 'array', items: SEARCH_ITEM_SCHEMA },
          totalMatched: { type: 'integer', required: true },
          scanComplete: { type: 'boolean' },
          skipReasons: { type: 'object', additionalProperties: true },
          matchedObserved: { type: 'integer' },
          matchedTotal: { type: 'integer' },
          pageComplete: { type: 'boolean' },
          displayTruncated: { type: 'boolean' },
          filesMatched: { type: 'integer' },
          outputMode: { type: 'string' },
          files: { type: 'array', items: { type: 'string' } },
          counts: { type: 'array', items: { type: 'object', additionalProperties: true } },
          nextCursor: { type: 'string' },
          notes: { type: 'array', items: { type: 'string' } },
        },
      },
      render: renderStored,
    },
    isConcurrencySafe: () => true,
    async execute(args: Record<string, unknown>, exec: ForgeExec | undefined) {
      try {
        const { rendered, value } = await runRequest(sidecar, {
          method: 'search',
          what: args.what,
          pattern: args.pattern ?? '',
          ...(args.patterns !== undefined ? { patterns: args.patterns } : {}),
          ...(args.mode !== undefined && args.mode !== 'auto' ? { mode: args.mode } : {}),
          root: workdirOf(exec),
          ...(args.path !== undefined ? { rel: args.path } : {}),
          ...(args.glob !== undefined ? { globs: args.glob } : {}),
          ...(args.multiline !== undefined ? { multiline: args.multiline } : {}),
          ...(args.beforeContext !== undefined ? { before: args.beforeContext } : {}),
          ...(args.afterContext !== undefined ? { after: args.afterContext } : {}),
          ...(args.outputMode !== undefined ? { outputMode: args.outputMode } : {}),
          ...(args.limit !== undefined ? { limit: args.limit } : {}),
          ...(args.cursor !== undefined ? { cursor: args.cursor } : {}),
        }, exec)
        return withRendered(rendered, value)
      } catch (error) {
        return failure(callErrorMessage(error))
      }
    },
  } as const
}

// ---------------------------------------------------------------------------
// forge_read — one file / symbol / batch
// ---------------------------------------------------------------------------

const READ_PARAMETERS: ParameterSchemaSpec = {
  path: { type: 'string', description: 'Absolute or workspace-relative file; path#Symbol selects a definition.' },
  symbol: { type: 'string', description: 'Exact qualified symbol; excludes offset and limit.' },
  format: { type: 'string', enum: ['text', 'hex'], description: 'text by default; hex shows 16-byte rows.' },
  offset: { type: 'integer', description: 'Single path: 1-based line or hex row; ignored with files/cursor.' },
  limit: { type: 'integer', description: 'Single path: up to 2,000 lines or hex rows; ignored with files/cursor.' },
  files: { type: 'array', description: '1-20 selections instead of path; each may specify a symbol or inclusive line range. Shared 32 KiB page; continue with cursor.', items: { type: 'object', additionalProperties: false, properties: {
    path: { type: 'string', required: true },
    symbol: { type: 'string', description: 'Exact symbol; excludes line ranges.' },
    startLine: { type: 'integer', description: '1-based inclusive start; defaults to 1 and excludes symbol.' },
    endLine: { type: 'integer', description: '1-based inclusive end >= startLine; defaults to EOF; excludes symbol.' },
  } } },
  cursor: { type: 'string', description: 'Continue the same batch snapshot.' },
}

const DOCUMENT_READ_PARAMETERS: ParameterSchemaSpec = {
  path: { type: 'string', required: true, description: 'One CSV, TSV, DOCX or PDF file, absolute or workspace-relative.' },
  format: { type: 'string', enum: ['auto', 'csv', 'tsv', 'docx', 'pdf'], description: 'auto detects the supported document format from the file extension.' },
  encoding: { type: 'string', enum: ['auto', 'utf-8', 'utf-16le', 'utf-16be'], description: 'CSV/TSV only. Auto detects the BOM and otherwise uses UTF-8.' },
  headerMode: { type: 'string', enum: ['first-row-header', 'no-header'], description: 'CSV/TSV only. Defaults to first-row-header.' },
  revision: { type: 'string', description: 'Continue a document read only when its previous SHA-256 still matches.' },
  charOffset: { type: 'integer', description: 'Continue an oversized document record using nextCharOffset.' },
  offset: { type: 'integer', description: '1-based record, paragraph or page offset. Continue with nextOffset.' },
  limit: { type: 'integer', description: 'Maximum records, paragraphs or pages per response.' },
}

const READ_ITEM_SCHEMA = {
  type: 'object',
  additionalProperties: false,
  properties: {
    path: { type: 'string', required: true },
    index: { type: 'integer' },
    revision: { type: 'string' },
    startLine: { type: 'integer' },
    endLine: { type: 'integer' },
    total: { type: 'integer' },
    complete: { type: 'boolean' },
    view: { type: 'string' },
    bytes: { type: 'integer' },
    error: { type: 'object', additionalProperties: false, properties: {
      code: { type: 'string', required: true }, message: { type: 'string', required: true }, recover: { type: 'string', required: true },
    } },
    capped: { type: 'boolean' },
    symbol: { type: 'string' },
    offset: { type: 'integer' },
    end: { type: 'integer' },
    text: { type: 'string' },
  },
} as const

const DOCUMENT_ITEM_SCHEMA = {
  type: 'object', additionalProperties: false,
  properties: {
    index: { type: 'integer' },
    row: { type: 'integer' }, cells: { type: 'array', items: { type: 'string' } },
    lineStart: { type: 'integer' }, lineEnd: { type: 'integer' },
    block: { type: 'integer' }, type: { type: 'string' }, text: { type: 'string' },
    table: { type: 'integer' }, cell: { type: 'integer' },
    page: { type: 'integer' }, runs: { type: 'array', items: { type: 'string' } },
    charOffset: { type: 'integer' }, charEnd: { type: 'integer' },
    recordComplete: { type: 'boolean' }, recordEncoding: { type: 'string' },
  },
} as const

const READ_OUTPUT_SCHEMA = {
  type: 'object',
  additionalProperties: false,
  properties: {
    items: { type: 'array', required: true, items: { oneOf: [READ_ITEM_SCHEMA, DOCUMENT_ITEM_SCHEMA] } },
    complete: { type: 'boolean', required: true },
    total: { type: 'integer', required: true },
    failed: { type: 'integer' },
    successComplete: { type: 'boolean' },
    format: { type: 'string' }, path: { type: 'string' }, revision: { type: 'string' }, bytes: { type: 'integer' },
    encoding: { type: 'string' }, header: { type: 'boolean' }, columns: { type: 'array', items: { type: 'string' } },
    nextCharOffset: { type: 'integer' }, notes: { type: 'array', items: { type: 'string' } },
    snapshot: { type: 'string' },
    nextCursor: { type: 'string' },
    nextOffset: { type: 'integer' },
    symbol: { type: 'string' },
  },
} as const

export function createReadTool(sidecar: Sidecar, _execProps: ExecProps) {
  return {
    name: 'forge_read',
    description: 'Read source, symbols or hex. Batch with files; continue pages with cursor or offset.',
    parameters: READ_PARAMETERS,
    hygiene: { zeroMeansAbsent: ['offset', 'limit'] },
    output: {
      schema: READ_OUTPUT_SCHEMA,
      render: renderStored,
    },
    isConcurrencySafe: () => true,
    async execute(args: Record<string, unknown>, exec: ForgeExec | undefined) {
      try {
        const files = Array.isArray(args.files) ? normalizeReadSelections(args.files) : undefined
        if (files && (files.length < 1 || files.length > 20)) throw new Error('files must contain 1-20 read selections')
        if (files && typeof args.path === 'string' && args.path.trim()) {
          throw new Error('files and path are mutually exclusive; choose one read target')
        }
        if (files && typeof args.symbol === 'string' && args.symbol.trim()) {
          throw new Error('batch reads use per-file symbol or line selectors; omit the top-level symbol')
        }
        if (args.format === 'hex' && files) {
          throw new Error('hex reads take one path; omit files')
        }
        if (args.format === 'hex' && typeof args.symbol === 'string' && args.symbol.trim()) {
          throw new Error('hex reads do not accept a symbol selector')
        }
        if (!files && args.cursor === undefined && (typeof args.path !== 'string' || !args.path.trim())) {
          throw new Error('path is required unless continuing a batch with cursor or passing files')
        }
        if (typeof args.path === 'string' && args.path.includes('#') && typeof args.symbol === 'string' && args.symbol.trim()) {
          throw new Error('use either path#Symbol or symbol, not both')
        }
        if (typeof args.symbol === 'string' && args.symbol.trim() && (args.offset !== undefined || args.limit !== undefined)) {
          throw new Error('symbol and offset/limit are mutually exclusive; read the symbol without page coordinates')
        }
        const { rendered, value } = await runRequest(sidecar, {
          method: 'read',
          root: workdirOf(exec),
          format: args.format === 'hex' ? 'hex' : 'text',
          ...(args.path !== undefined ? { path: args.path } : {}),
          ...(args.symbol !== undefined ? { symbol: args.symbol } : {}),
          ...(args.offset !== undefined ? { offset: args.offset } : {}),
          ...(args.limit !== undefined ? { limit: args.limit } : {}),
          ...(files !== undefined ? { files } : {}),
          ...(args.cursor !== undefined ? { cursor: args.cursor } : {}),
        }, exec)
        return withRendered(rendered, value)
      } catch (error) {
        return failure(callErrorMessage(error))
      }
    },
  } as const
}

function normalizeReadSelections(files: Record<string, unknown>[]): Record<string, unknown>[] {
  return files.map(file => {
    const selection = { ...file }
    if (typeof selection.symbol === 'string' && !selection.symbol.trim()) delete selection.symbol
    if (selection.startLine === 0) delete selection.startLine
    if (selection.endLine === 0) delete selection.endLine
    if (typeof selection.symbol === 'string' && (selection.startLine !== undefined || selection.endLine !== undefined)) {
      throw new Error('symbol and line range are mutually exclusive; drop one of them')
    }
    return selection
  })
}

export function createDocumentReadTool(sidecar: Sidecar, _execProps: ExecProps) {
  return {
    name: 'forge_read_document',
    description: 'Read CSV, TSV, DOCX or PDF files. Use forge_read for source text, symbols or hex.',
    parameters: DOCUMENT_READ_PARAMETERS,
    hygiene: {
      zeroMeansAbsent: ['offset', 'limit', 'charOffset'],
      modeFrom: (args: Record<string, unknown>) => documentFormat(args),
      defaultOnlyIn: { encoding: ['csv', 'tsv'], headerMode: ['csv', 'tsv'] },
      defaults: { encoding: 'auto', headerMode: 'first-row-header' },
    },
    output: { schema: READ_OUTPUT_SCHEMA, render: renderStored },
    isConcurrencySafe: () => true,
    async execute(args: Record<string, unknown>, exec: ForgeExec | undefined) {
      try {
        if (typeof args.path !== 'string' || !args.path.trim()) throw new Error('path is required for a document read')
        const format = documentFormat(args)
        if (!format) throw new Error('format=auto requires a .csv, .tsv, .docx or .pdf path')
        const table = format === 'csv' || format === 'tsv'
        const encoding = args.encoding === 'auto' || (!table && args.encoding === 'utf-8') ? undefined : args.encoding
        if (!table && encoding !== undefined) throw new Error('encoding applies only to CSV/TSV reads')
        if (!table && args.headerMode === 'no-header') throw new Error('headerMode applies only to CSV/TSV reads')
        const { rendered, value } = await runRequest(sidecar, {
          method: 'read',
          root: workdirOf(exec),
          path: args.path,
          format,
          ...(encoding !== undefined ? { encoding } : {}),
          ...(table && args.headerMode === 'no-header' ? { header: false } : {}),
          ...(args.revision !== undefined ? { revision: args.revision } : {}),
          ...(args.charOffset !== undefined ? { charOffset: args.charOffset } : {}),
          ...(args.offset !== undefined ? { offset: args.offset } : {}),
          ...(args.limit !== undefined ? { limit: args.limit } : {}),
        }, exec)
        return withRendered(rendered, value)
      } catch (error) {
        return failure(callErrorMessage(error))
      }
    },
  } as const
}

function documentFormat(args: Record<string, unknown>): string | undefined {
  const requested = typeof args.format === 'string' && args.format !== 'auto'
    ? args.format
    : path.extname(String(args.path ?? '')).slice(1).toLowerCase()
  return ['csv', 'tsv', 'docx', 'pdf'].includes(requested) ? requested : undefined
}

// ---------------------------------------------------------------------------
// Scoped replacement and ambiguity resolution
// ---------------------------------------------------------------------------

export function createReplaceTool(sidecar: Sidecar, ledgerServices?: DshLedgerServices) {
  return {
    name: 'forge_replace',
    description: 'Replace literal text in a file or directory scope. Use forge_edit for anchored changes.',
    parameters: {
      path: { type: 'string', required: true, description: 'File or directory scope; at most 10 matching files.' },
      pattern: { type: 'string', required: true, description: 'Nonempty literal to find.' },
      replacement: { type: 'string', required: true, description: 'Replacement text; empty deletes matches.' },
      glob: { type: 'array', items: { type: 'string' }, description: 'Relative include/exclude filters for directories.' },
      maxReplacements: { type: 'integer', description: 'Occurrence limit (default 100; range 1-100000).' },
      reason: { type: 'string', description: 'Required on commit; recorded in the ledger.' },
      dryRun: { type: 'boolean', description: 'Preview without writing files or ledger.' },
      teamTaskId: { type: 'string', description: 'Optional active Team task ID; auto-selected when unique.' },
    } satisfies ParameterSchemaSpec,
    hygiene: { keepEmpty: ['replacement'], zeroMeansAbsent: ['maxReplacements'] },
    output: { schema: EDIT_OUTPUT_SCHEMA, render: renderStored },
    isConcurrencySafe: (args?: Record<string, unknown>) => args?.dryRun === true,
    async execute(args: Record<string, unknown>, exec: ForgeExec | undefined) {
      try {
        if (typeof args.path !== 'string' || !args.path.trim()) throw new Error('path is required for forge_replace')
        if (typeof args.pattern !== 'string' || !args.pattern.length) throw new Error('pattern must be nonempty')
        if (typeof args.replacement !== 'string') throw new Error('replacement is required and may be empty')
        const { rendered, value } = await runRequest(sidecar, {
          method: 'edit', root: workdirOf(exec), path: args.path, pattern: args.pattern,
          replacement: args.replacement,
          ...(args.glob !== undefined ? { glob: args.glob } : {}),
          ...(args.maxReplacements !== undefined ? { maxReplacements: args.maxReplacements } : {}),
          ...(args.reason !== undefined ? { reason: args.reason } : {}),
          ...(args.dryRun !== undefined ? { dryRun: args.dryRun } : {}),
          ...(args.teamTaskId !== undefined ? { teamTaskId: args.teamTaskId } : {}),
        }, exec, ledgerServices)
        return withRendered(rendered, value)
      } catch (error) {
        return failure(callErrorMessage(error))
      }
    },
  } as const
}

export function createEditChoiceTool(sidecar: Sidecar, ledgerServices?: DshLedgerServices) {
  return {
    name: 'forge_edit_choice',
    description: 'Resolve a forge_edit ticket with zero-based indexes, a comma-separated list, or all. Ticket stays bound to its Agent, task, workspace and revision.',
    parameters: {
      ticket: { type: 'string', required: true, description: 'Ticket from forge_edit.' },
      choice: { type: 'string', required: true, description: 'Zero-based index(es), comma-separated, or all.' },
      receipt: { type: 'string', enum: ['summary', 'diff'], description: 'Default summary; diff appends committed hunks.' },
    } satisfies ParameterSchemaSpec,
    output: { schema: EDIT_OUTPUT_SCHEMA, render: renderStored },
    isConcurrencySafe: () => false,
    async execute(args: Record<string, unknown>, exec: ForgeExec | undefined) {
      try {
        if (typeof args.ticket !== 'string' || !args.ticket.trim()) throw new Error('ticket is required')
        if (typeof args.choice !== 'string' || !args.choice.trim()) throw new Error('choice is required')
        const { rendered, value } = await runRequest(sidecar, {
          method: 'edit', root: workdirOf(exec), ticket: args.ticket, choice: args.choice,
          ...(args.receipt !== undefined ? { receipt: args.receipt } : {}),
        }, exec, ledgerServices)
        return withRendered(rendered, value)
      } catch (error) {
        return failure(callErrorMessage(error))
      }
    },
  } as const
}

// ---------------------------------------------------------------------------
// forge_symbols — outline / definitions / references
// ---------------------------------------------------------------------------

const SYMBOLS_PARAMETERS: ParameterSchemaSpec = {
  view: { type: 'string', required: true, enum: ['outline', 'definitions', 'references'], description: 'outline lists one file; definitions locate a symbol; references return candidates.' },
  path: { type: 'string', description: 'outline: one file; definitions/references: search root (default workspace).' },
  symbol: { type: 'string', description: 'Symbol name for definitions/references; omit for outline.' },
  cursor: { type: 'string', description: 'Continue from nextCursor.' },
}

export function createSymbolsTool(sidecar: Sidecar, _execProps: ExecProps) {
  return {
    name: 'forge_symbols',
    description: 'Inspect symbol definitions or reference candidates in 11 languages.',
    parameters: SYMBOLS_PARAMETERS,
    output: {
      schema: {
        type: 'object',
        additionalProperties: false,
        properties: {
          items: { type: 'array', required: true, items: { type: 'object', additionalProperties: true } },
          total: { type: 'integer', required: true },
          nextCursor: { type: 'string' },
          notes: { type: 'array', items: { type: 'string' } },
        },
      },
      render: renderStored,
    },
    isConcurrencySafe: () => true,
    async execute(args: Record<string, unknown>, exec: ForgeExec | undefined) {
      try {
        const { rendered, value } = await runRequest(sidecar, {
          method: 'symbols',
          view: args.view,
          root: workdirOf(exec),
          ...(args.path !== undefined ? { path: args.path } : {}),
          ...(args.symbol !== undefined ? { symbol: args.symbol } : {}),
          ...(args.cursor !== undefined ? { cursor: args.cursor } : {}),
        }, exec)
        return withRendered(rendered, value)
      } catch (error) {
        return failure(callErrorMessage(error))
      }
    },
  } as const
}

function callErrorMessage(error: unknown): string {
  if (error instanceof SidecarCallError) return error.message
  if (error instanceof Error) return error.message
  return String(error)
}

/** The four resident factories in registration order (prompt-surface meter uses the schemas). */
export function residentFactories(sidecar: Sidecar, execProps: ExecProps) {
  return [
    createSearchTool(sidecar, execProps),
    createReadTool(sidecar, execProps),
    createDocumentReadTool(sidecar, execProps),
    createEditTool(sidecar, execProps),
    createEditLinesTool(sidecar),
    createEditSymbolTool(sidecar),
    createReplaceTool(sidecar),
    createEditChoiceTool(sidecar),
    createSymbolsTool(sidecar, execProps),
  ]
}
