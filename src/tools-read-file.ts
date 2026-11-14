/**
 * `ff_read`: one call, one window — the fix for turn-multiplied read cost.
 *
 * The built-in `read` returns about 8 KiB per call, so a 90 KiB source costs a
 * dozen model rounds and every later round re-sends all of them; measured on
 * `ff_file action=read`, which pages at the same 8 KiB, one 90.3 KiB file cost
 * 12 calls / 93,270 bytes. Nothing here is new machinery: the window, the line
 * cap, the per-line truncation and the footer wording are the host's own
 * `formatReadOutput` numbers, so a plain whole-file page comes back byte-equal
 * to the built-in and the only change the model sees is how many pages there
 * are. `files` reuses the batch reader with the same window.
 *
 * A page is 50 KiB of rendered text, not of JSON: the caller pays for what the
 * model reads. `jsonBytes` is tracked alongside because the same text also
 * travels in the value for the client card, and a page must not double its
 * footprint in escaped form.
 *
 * One deliberate divergence from the host counter: its budget counts the line
 * body alone, this one counts `N: ` too. The prefix really is in the output, so
 * a page here fits a few percent fewer lines and never overruns what the model
 * pays for — the content of each line is still byte-identical.
 */
import { existsSync } from 'node:fs'
import path from 'node:path'
import { workdirOf, type ForgeExec, type ToolFailure } from './core.ts'
import { sourceRead, sourceSymbol } from './source-read.ts'
import { createBatchReader, type ReadManyPage } from './read-many.ts'
import { jsonBytes, OUTPUT_PAGE_BYTES } from './output-budget.ts'

/** The host's own single-file cap; matching it is what makes a page byte-equal. */
export const READ_WINDOW_BYTES = 50 * 1024
export const READ_MAX_LINES = 2000
export const READ_LINE_MAX_CHARS = 2000
/**
 * Whole-file ceiling before paging. Above this the file must be reached by
 * `offset` or by `ff_grep`; the host streams instead, which forge does not.
 */
export const READ_SOURCE_BYTES = 8 * 1024 * 1024

export interface ReadItem {
  index: number
  path: string
  snapshot: string
  startLine: number
  endLine: number
  total: number
  text: string
  complete: boolean
  /** Path mode only: the window ended on bytes rather than on `limit`. */
  capped?: boolean
  /** Batch mode only: UTF-16 offsets inside the selection. */
  offset?: number
  end?: number
}
export interface ReadPage {
  items: ReadItem[]
  complete: boolean
  total: number
  snapshot?: string
  nextCursor?: string
  nextOffset?: number
  symbol?: string
}

const READ_ITEM_SCHEMA = {
  type: 'object',
  additionalProperties: false,
  properties: {
    index: { type: 'integer' },
    path: { type: 'string', required: true },
    snapshot: { type: 'string', required: true },
    startLine: { type: 'integer', required: true },
    endLine: { type: 'integer', required: true },
    total: { type: 'integer', required: true },
    text: { type: 'string', required: true },
    complete: { type: 'boolean', required: true },
    capped: { type: 'boolean' },
    offset: { type: 'integer' },
    end: { type: 'integer' },
  },
} as const

function failure(error: string): ToolFailure {
  return { error }
}
function text(value: string): Array<{ type: 'text'; text: string }> {
  return [{ type: 'text', text: value }]
}
/** The host's own per-line rule; the marker is part of the built-in's contract. */
function truncateLine(line: string): string {
  return line.length > READ_LINE_MAX_CHARS
    ? `${line.slice(0, READ_LINE_MAX_CHARS)}... (line truncated to ${READ_LINE_MAX_CHARS} chars)`
    : line
}
/**
 * `<file>#<Symbol>` splits only when the head names a real file and the whole
 * string does not. `a#b.txt` is a legal Windows filename, and the host's
 * authorization guard splits it blind — resolving here first keeps that from
 * turning a literal name into a mystery.
 */
export function splitTarget(raw: string, cwd: string): { file: string; symbol?: string } {
  const hash = raw.lastIndexOf('#')
  if (hash <= 0 || hash === raw.length - 1) return { file: raw }
  if (existsSync(path.resolve(cwd, raw))) return { file: raw }
  const head = raw.slice(0, hash)
  if (!existsSync(path.resolve(cwd, head))) return { file: raw }
  return { file: head, symbol: raw.slice(hash + 1) }
}

/**
 * One window of numbered lines.
 *
 * Line numbers are absolute and the trailing empty segment of a text ending in
 * a newline counts as a line — both are the host's convention, and both are
 * what makes the parity check a byte comparison instead of a judgement call.
 *
 * @param text - LF-normalized source.
 * @param rangeStart - first line of the selection, 1-based.
 * @param rangeEnd - last line of the selection, inclusive.
 * @param from - first line to return; at least `rangeStart`.
 * @param limit - maximum lines to return.
 */
export function readWindow(text: string, rangeStart: number, rangeEnd: number, from: number, limit: number) {
  const lines = text.split('\n')
  if (rangeEnd < rangeStart) throw new Error('selection range is empty')
  const body: string[] = []
  let usedText = 0, usedJson = 0, lastLine = from - 1
  const stop = Math.min(rangeEnd, from + limit - 1)
  for (let line = from; line <= stop; line++) {
    const rendered = `${line}: ${truncateLine(lines[line - 1] ?? '')}`
    const gap = body.length ? 1 : 0
    const textSize = Buffer.byteLength(rendered, 'utf8') + gap
    const jsonSize = jsonBytes(rendered) + gap
    // The escaped copy travels in the tool value for the client card; a page
    // must not cost its own size twice.
    if (usedText + textSize > READ_WINDOW_BYTES || usedJson + jsonSize > READ_WINDOW_BYTES + OUTPUT_PAGE_BYTES) break
    usedText += textSize
    usedJson += jsonSize
    body.push(rendered)
    lastLine = line
  }
  if (!body.length) {
    throw new Error(`line ${from} alone exceeds the ${READ_WINDOW_BYTES}-byte read window; read it with ff_grep or a narrower line range`)
  }
  return {
    text: body.join('\n'),
    endLine: lastLine,
    /** The window ended on bytes, not on the requested line count. */
    capped: lastLine < stop,
  }
}

/** One window of a single file, plus the symbol range when one was selected. */
export async function readOneFile(
  file: string,
  options: { symbol?: string; offset?: number; limit?: number },
  exec: ForgeExec | undefined,
): Promise<ReadPage> {
  const source = await sourceRead(file, exec, READ_SOURCE_BYTES)
  const fileLines = source.text.split('\n').length
  let rangeStart = 1, rangeEnd = fileLines, symbol: string | undefined
  if (options.symbol !== undefined) {
    if (options.offset !== undefined || options.limit !== undefined) {
      throw new Error('symbol selects its own range; drop offset and limit')
    }
    const resolved = await sourceSymbol(source, options.symbol)
    rangeStart = resolved.symbol.commentStartLine ?? resolved.symbol.startLine
    rangeEnd = Math.min(resolved.symbol.endLine, fileLines)
    symbol = resolved.symbol.qualifiedName
  }
  const total = rangeEnd - rangeStart + 1
  const from = options.offset ?? rangeStart
  if (!Number.isSafeInteger(from) || from < rangeStart) {
    throw new Error(`offset must be an integer at least ${rangeStart} for this selection`)
  }
  const limit = options.limit ?? READ_MAX_LINES
  if (!Number.isSafeInteger(limit) || limit < 1) throw new Error('limit must be a positive integer')
  const base = { path: source.file, snapshot: source.snapshot, total }
  // Past the last line is a finished read, not an error: a caller that walked a
  // file precisely to its end must not have to guess whether it is done.
  if (from > rangeEnd) {
    return { items: [], complete: true, total, snapshot: source.snapshot, ...(symbol ? { symbol } : {}) }
  }
  const window = readWindow(source.text, rangeStart, rangeEnd, from, limit)
  const item: ReadItem = {
    index: 0, ...base,
    startLine: from, endLine: window.endLine,
    text: window.text, complete: window.endLine >= rangeEnd,
    ...(window.capped ? { capped: true } : {}),
  }
  const page: ReadPage = {
    items: [item], complete: item.complete, total, snapshot: source.snapshot,
    ...(item.complete ? {} : { nextOffset: window.endLine + 1 }),
    ...(symbol ? { symbol } : {}),
  }
  return page
}

export function createReadFileTool() {
  // Two windows, for two different reasons. A single big file needs the wide one
  // because each page is a whole round of context; a batch of files already
  // amortises the round across selections, so it keeps the tighter page — and a
  // 50 KiB batch value would double in escaped form for no round saved.
  const batch = createBatchReader()
  return {
    name: 'ff_read',
    description: 'Read source: path with optional offset/limit, symbol or path#Symbol for one definition, or files for 1–20 files in one call. Numbered lines, one 50 KiB window per page; continue with offset (path) or cursor (files).',
    parameters: {
      path: { type: 'string', description: 'Single file, absolute or workspace-relative; `<file>#<Symbol>` reads that definition only. Literal, including #.' },
      symbol: { type: 'string', description: 'With path: exact qualified symbol, including its leading comment. Excludes offset/limit.' },
      offset: { type: 'integer', description: `First line, 1-based; default 1. Also the continuation from an incomplete page.` },
      limit: { type: 'integer', description: `Maximum lines; default and maximum ${READ_MAX_LINES}.` },
      ...batch.parameters,
    },
    output: {
      schema: {
        type: 'object',
        additionalProperties: false,
        properties: {
          items: { type: 'array', required: true, items: READ_ITEM_SCHEMA },
          complete: { type: 'boolean', required: true },
          total: { type: 'integer', required: true },
          snapshot: { type: 'string' },
          nextCursor: { type: 'string' },
          nextOffset: { type: 'integer' },
          symbol: { type: 'string' },
        },
      },
      render: (args: { files?: unknown; cursor?: unknown; path?: string }, value: ReadPage) => {
        if (Array.isArray(args.files) || typeof args.cursor === 'string') return batch.output.render(args, value as ReadManyPage)
        const item = value.items[0]
        if (!item) return text(`<path>${args.path ?? ''}</path>\n<type>file</type>\n<content>\n(offset is past the last line; total ${value.total} lines)\n</content>`)
        const lines = [`<path>${item.path}</path>`, '<type>file</type>', '<content>', item.text, '']
        if (item.capped) lines.push(`(Output capped. Showing lines ${item.startLine}-${item.endLine}. Use offset=${item.endLine + 1} to continue.)`)
        else if (!item.complete) lines.push(`(Showing lines ${item.startLine}-${item.endLine} of ${value.total}. Use offset=${item.endLine + 1} to continue.)`)
        else if (value.symbol) lines.push(`(Symbol ${value.symbol}: lines ${item.startLine}-${item.endLine} of ${value.total}.)`)
        else lines.push(`(End of file - total ${value.total} lines)`)
        lines.push('</content>')
        return text(lines.join('\n'))
      },
    },
    // `files` and `cursor` decide their own mode; a completion artifact that
    // pads `files: []` next to a real `path` must not flip the call into batch.
    hygiene: {
      modeFrom: (args: Record<string, unknown>) => {
        if (typeof args.cursor === 'string' && args.cursor !== '') return 'cursor'
        return Array.isArray(args.files) && args.files.length > 0 ? 'files' : 'path'
      },
      onlyIn: {
        path: ['path'], symbol: ['path'], offset: ['path'], limit: ['path'],
        files: ['files'], cursor: ['cursor'],
      },
      zeroMeansAbsent: ['offset', 'limit'],
    },
    isConcurrencySafe: () => true,
    async execute(args: Record<string, unknown>, exec: ForgeExec | undefined): Promise<ReadPage | ToolFailure> {
      // Dispatch drops the keys of the mode it is not entering, so an argument
      // this tool does not take would otherwise vanish without a word.
      const foreign = Object.keys(args).find((key) => !['path', 'symbol', 'offset', 'limit', 'files', 'cursor'].includes(key))
      if (foreign !== undefined) return failure(`parameter "${foreign}" is not used by ff_read; pass path (+offset/limit), files, or cursor alone`)
      if (args.cursor !== undefined) return batch.execute({ cursor: args.cursor }, exec)
      if (Array.isArray(args.files)) return batch.execute({ files: args.files }, exec)
      const raw = typeof args.path === 'string' ? args.path.trim() : ''
      if (!raw) return failure('path or files is required')
      const cwd = workdirOf(exec)
      const target = splitTarget(raw, cwd)
      const explicit = typeof args.symbol === 'string' ? args.symbol.trim() : ''
      const symbol = explicit || target.symbol
      return readOneFile(path.resolve(cwd, target.file), {
        ...(symbol ? { symbol } : {}),
        ...(typeof args.offset === 'number' ? { offset: args.offset } : {}),
        ...(typeof args.limit === 'number' ? { limit: args.limit } : {}),
      }, exec)
    },
  } as const
}
