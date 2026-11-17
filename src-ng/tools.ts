/**
 * dsh-forge-ng tool factories: four resident tools over the forge-core
 * sidecar (docs/ng-rewrite-spec.md §1). The Rust engine owns semantics and
 * byte budgets; each factory only declares a lean schema, forwards the call,
 * and hands the sidecar's rendered text to the model through a WeakMap —
 * the value channel stays a structural core with no rendered copy.
 *
 * @module dsh-forge-ng/tools
 */
import path from 'node:path'
import type { ParameterSchemaSpec, ValueSchemaSpec } from '@deepseek-ai/dsh-tools'
import { workdirOf, type ForgeExec, type ToolFailure } from './exec.ts'
import { Sidecar, SidecarCallError } from './sidecar.ts'
import { runRequest } from './requests.ts'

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
  what: { type: 'string', required: true, enum: ['name', 'path', 'content'], description: 'name: fuzzy filename (typos tolerated); path: glob pattern relative to path root; content: text search.' },
  pattern: { type: 'string', description: 'name/path: the query or glob ("!" prefix excludes, in path mode). content: the text to find.' },
  patterns: { type: 'array', items: { type: 'string' }, description: 'content only: 2-16 literals OR-matched in one pass. Excludes pattern.' },
  mode: { type: 'string', enum: ['fuzzy', 'plain', 'regex'], description: 'content only: default fuzzy for a word; plain literal; regex case-sensitive unless (?i).' },
  path: { type: 'string', description: 'Root directory or file; absolute or workspace-relative, default workspace.' },
  glob: { type: 'array', items: { type: 'string' }, description: 'Relative-path glob filter; "!" excludes. Applies after path.' },
  multiline: { type: 'boolean', description: 'content + plain/regex: match across lines; counts nonoverlapping matches, not matching lines. Default false; regex dot needs (?s) to include newlines.' },
  beforeContext: { type: 'integer', description: 'content: lines before each hit, 0-20; default 0.' },
  afterContext: { type: 'integer', description: 'content: lines after each hit, 0-20; default 0.' },
  outputMode: { type: 'string', enum: ['content', 'files_with_matches', 'count', 'summary'], description: 'content (default) returns lines; the others answer the whole tree.' },
  limit: { type: 'integer', description: `Hits per page (default ${LIMIT.default}, max ${LIMIT.max}); pages also stop at 32 KiB rendered.` },
  cursor: { type: 'string', description: 'Previous nextCursor; keep all other arguments unchanged.' },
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
    description: 'Search the workspace: fuzzy file names (what=name, typo-tolerant), path patterns (what=path, glob syntax), or contents (what=content: fuzzy/plain/regex, 2-16 literal OR via patterns). '
      + 'Pages stop at 32 KiB rendered; paginate with cursor. Counts scan beyond display caps; scanComplete=false means totals are lower bounds.',
    parameters: SEARCH_PARAMETERS,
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
          ...(args.mode !== undefined ? { mode: args.mode } : {}),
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
  path: { type: 'string', description: 'Single file, absolute or workspace-relative; `<file>#<Symbol>` reads that definition. Literal, including #.' },
  symbol: { type: 'string', description: 'With path: exact qualified symbol, including its leading comment. Excludes offset/limit.' },
  format: { type: 'string', enum: ['auto', 'text', 'hex', 'csv', 'tsv', 'docx', 'pdf'], description: 'Single file: auto detects document extensions; otherwise UTF-8 text. hex shows 16 bytes per row; text forces raw source.' },
  encoding: { type: 'string', enum: ['utf-8', 'utf-16le', 'utf-16be'], description: 'CSV/TSV encoding; default BOM detection, then utf-8.' },
  header: { type: 'boolean', description: 'CSV/TSV first record is the header; default true.' },
  revision: { type: 'string', description: 'Document continuation: previous SHA-256; refuse changed content before combining record fragments.' },
  charOffset: { type: 'integer', description: 'Document continuation only: copy nextCharOffset for an oversized record fragment; default 0.' },
  offset: { type: 'integer', description: '1-based line, hex row, CSV record, DOCX paragraph or PDF page; continue with nextOffset.' },
  limit: { type: 'integer', description: 'Maximum units per page; text/hex up to 2000, documents up to 1000 (PDF 100).' },
  files: { type: 'array', description: '1-20 selections instead of path: [{path, symbol?, startLine?, endLine?}]. Shared 32 KiB page.', items: { type: 'object', additionalProperties: false, properties: {
    path: { type: 'string', required: true },
    symbol: { type: 'string' },
    startLine: { type: 'integer' },
    endLine: { type: 'integer' },
  } } },
  cursor: { type: 'string', description: 'Continue the same batch snapshot, alone.' },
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

export function createReadTool(sidecar: Sidecar, _execProps: ExecProps) {
  return {
    name: 'forge_read',
    description: 'Read files: streaming UTF-8, exact path#Symbol, hex, CSV/TSV, DOCX or PDF text. Single-file pages up to 64 KiB; files batches 1-20 text selections with per-item errors. Successful reads carry full-file SHA-256 revision; continue with returned coordinates.',
    parameters: READ_PARAMETERS,
    hygiene: {
      modeFrom: (args: Record<string, unknown>) => args.files || args.cursor ? 'batch'
        : args.format && args.format !== 'auto' ? String(args.format)
          : path.extname(String(args.path ?? '')).slice(1).toLowerCase() || 'text',
      onlyIn: { encoding: ['csv', 'tsv'], header: ['csv', 'tsv'] },
      defaultOnlyIn: { charOffset: ['csv', 'tsv', 'docx', 'pdf'] },
      defaults: { charOffset: 0 },
    },
    output: {
      schema: {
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
      },
      render: renderStored,
    },
    isConcurrencySafe: () => true,
    async execute(args: Record<string, unknown>, exec: ForgeExec | undefined) {
      try {
        const { rendered, value } = await runRequest(sidecar, {
          method: 'read',
          root: workdirOf(exec),
          ...(args.path !== undefined ? { path: args.path } : {}),
          ...(args.symbol !== undefined ? { symbol: args.symbol } : {}),
          ...(args.format !== undefined ? { format: args.format } : {}),
          ...(args.encoding !== undefined ? { encoding: args.encoding } : {}),
          ...(args.header !== undefined ? { header: args.header } : {}),
          ...(args.charOffset !== undefined ? { charOffset: args.charOffset } : {}),
          ...(args.revision !== undefined ? { revision: args.revision } : {}),
          ...(args.offset !== undefined ? { offset: args.offset } : {}),
          ...(args.limit !== undefined ? { limit: args.limit } : {}),
          ...(args.files !== undefined ? { files: args.files } : {}),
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
// forge_edit — batch edits, one file or several
// ---------------------------------------------------------------------------

const STEP_SCHEMA = {
  type: 'object',
  additionalProperties: false,
  properties: {
    find: { type: 'string', description: 'Text to locate (whole lines unless match=literal).' },
    replaceWith: { type: 'string', description: 'Replacement; empty deletes the match.' },
    start: { type: 'integer', description: 'First line, 1-based. With text replaces those lines; alone deletes; with after omitted.' },
    end: { type: 'integer', description: 'Inclusive last line; default start.' },
    after: { type: 'integer', description: 'Insert after this line instead; 0 = file start.' },
    text: { type: 'string', description: 'New content for start/end or after.' },
    expect: { type: 'string', description: 'Expected existing text; re-anchor within ±20 lines when it moved.' },
    inline: { type: 'boolean', description: 'Single-line find: match a substring.' },
  },
} as const

const EDIT_PARAMETERS: ParameterSchemaSpec = {
  dryRun: { type: 'boolean', description: 'Preview the real edit plan and diff without writing files, ledger or tickets. Default false.' },
  pattern: { type: 'string', description: 'Directory/file-wide literal replacement mode; excludes steps/files/sourceSymbol/ticket.' },
  replacement: { type: 'string', description: 'Literal replacement text for pattern; empty deletes all occurrences.' },
  glob: { type: 'array', items: { type: 'string' }, description: 'Replacement mode only: same include/exclude glob semantics as forge_search.' },
  maxReplacements: { type: 'integer', description: 'Replacement mode: total occurrence limit, default 100, max 100000. More than 10 matched files or this limit rejects the whole plan.' },
  path: { type: 'string', description: 'File to edit; required unless files or ticket.' },
  steps: { type: 'array', items: STEP_SCHEMA, description: '1-50 edits to path in ONE call; the present fields pick the verb. All steps address the ORIGINAL snapshot; overlaps fail.' },
  files: { type: 'array', description: '1-10 files instead: [{path, steps:[...], revision?}]. One ledger batch.', items: { type: 'object', additionalProperties: false, properties: {
    path: { type: 'string', required: true },
    steps: { type: 'array', required: true, items: STEP_SCHEMA },
    revision: { type: 'string' },
  } } },
  match: { type: 'string', enum: ['block', 'literal'], description: 'Default block (indentation tolerance); literal is exact substrings.' },
  reason: { type: 'string', description: 'Why this change; recorded in the ledger. Required.' },
  revision: { type: 'string', description: 'Optional CAS from forge_read; mismatch refuses the write.' },
  receipt: { type: 'string', enum: ['summary', 'diff'], description: 'Default summary; diff appends committed hunks.' },
  sourceSymbol: { type: 'string', description: 'Exact qualified symbol to replace/delete or anchor an insert.' },
  edit: { type: 'string', enum: ['replace', 'delete', 'insert_before', 'insert_after'], description: 'Required with sourceSymbol.' },
  content: { type: 'string', description: 'Required for symbol edit except delete.' },
  ticket: { type: 'string', description: 'Ticket id from an ambiguous edit. Path-less resend with choice.' },
  choice: { type: 'string', description: 'Ticket only: one index, "2,3", or "all".' },
  revertOnSyntaxError: { type: 'boolean', description: 'Default true: reject syntax errors introduced into a clean file.' },
}

export function createEditTool(sidecar: Sidecar, _execProps: ExecProps) {
  return {
    name: 'forge_edit',
    description: 'Batch independent edits in ONE call: {path,steps:[...]} or files:[{path,steps}] for 1-10 files. Block matching tolerates indentation; expect re-anchors ±20 lines; ambiguity writes nothing and returns a ticket. revision (from forge_read) makes the write content-bound.',
    parameters: EDIT_PARAMETERS,
    hygiene: { keepEmptyWhen: (args: Record<string, unknown>) => [
      ...(typeof args.sourceSymbol === 'string' && args.sourceSymbol.trim() ? ['content'] : []),
      ...(typeof args.pattern === 'string' && args.pattern.length ? ['pattern', 'replacement'] : []),
    ] },
    output: {
      schema: {
        type: 'object',
        additionalProperties: false,
        properties: {
          status: { type: 'string', required: true },
          batch: { type: 'integer' },
          applied: { type: 'integer' },
          dryRun: { type: 'boolean' },
          wouldApply: { type: 'integer' },
          planRevision: { type: 'string' },
          matched: { type: 'integer' },
          filesMatched: { type: 'integer' },
          skipped: { type: 'integer' },
          files: { type: 'array', items: { type: 'object', additionalProperties: true } },
          ticket: { type: 'string' },
          file: { type: 'string' },
          reports: { type: 'array', items: { type: 'object', additionalProperties: true } },
          reason: { type: 'string' },
          candidates: { type: 'array', items: { type: 'object', additionalProperties: true } },
          diff: { type: 'object', additionalProperties: true },
          notes: { type: 'array', items: { type: 'string' } },
        },
      },
      render: renderStored,
    },
    isConcurrencySafe: (args?: Record<string, unknown>) => args?.dryRun === true,
    async execute(args: Record<string, unknown>, exec: ForgeExec | undefined) {
      try {
        const { rendered, value } = await runRequest(sidecar, {
          method: 'edit',
          root: workdirOf(exec),
          ...(args.dryRun !== undefined ? { dryRun: args.dryRun } : {}),
          ...(args.pattern !== undefined ? { pattern: args.pattern } : {}),
          ...(args.replacement !== undefined ? { replacement: args.replacement } : {}),
          ...(args.glob !== undefined ? { glob: args.glob } : {}),
          ...(args.maxReplacements !== undefined ? { maxReplacements: args.maxReplacements } : {}),
          ...(args.path !== undefined ? { path: args.path } : {}),
          ...(args.steps !== undefined ? { steps: args.steps } : {}),
          ...(args.files !== undefined ? { files: args.files } : {}),
          ...(args.match !== undefined ? { match: args.match } : {}),
          ...(args.reason !== undefined ? { reason: args.reason } : {}),
          ...(args.revision !== undefined ? { revision: args.revision } : {}),
          ...(args.receipt !== undefined ? { receipt: args.receipt } : {}),
          ...(args.sourceSymbol !== undefined ? { sourceSymbol: args.sourceSymbol } : {}),
          ...(args.edit !== undefined ? { edit: args.edit } : {}),
          ...(args.content !== undefined ? { content: args.content } : {}),
          ...(args.ticket !== undefined ? { ticket: args.ticket } : {}),
          ...(args.choice !== undefined ? { choice: args.choice } : {}),
          ...(args.revertOnSyntaxError !== undefined ? { revertOnSyntaxError: args.revertOnSyntaxError } : {}),
        }, exec)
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
  view: { type: 'string', required: true, enum: ['outline', 'definitions', 'references'], description: 'outline: definitions in one file; definitions: locate a symbol across the workspace; references: usage candidates by evidence type.' },
  path: { type: 'string', description: 'outline: one file. definitions/references: scope root, default workspace.' },
  symbol: { type: 'string', description: 'definitions/references: symbol name, exact or qualified.' },
  cursor: { type: 'string', description: 'Continue a paged result.' },
}

export function createSymbolsTool(sidecar: Sidecar, _execProps: ExecProps) {
  return {
    name: 'forge_symbols',
    description: 'Symbol layer: view=outline lists definitions of one file; view=definitions locates a symbol; view=references shows usage candidates (not rename-proof). 11 languages via tree-sitter.',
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
    createEditTool(sidecar, execProps),
    createSymbolsTool(sidecar, execProps),
  ]
}
