/**
 * Deterministic recursive-descent parser for ProjectForge Query pipelines.
 * Compiles compact pipeline expressions directly into the Rust v2 `steps[]` IR
 * without eval or dynamic code execution.
 *
 * Examples:
 *   read(["src/a.ts:1-40", "src/b.ts#render"])
 *   search("TODO", path="src", before=1, after=1, limit=20)
 *   files("src/**\/*.ts") | outline() | filter(kind == "function") | limit(20)
 *   unit("a.ts#calc") | stageEdit(node="return:0", replace="x + 1")
 *
 * @module dsh-forge-ng/query-dsl
 */

type Data = Record<string, unknown>

export interface QueryStep {
  op: string
  args?: Data
  where?: Data
  fields?: string[]
  count?: number
}

const SOURCE_OPS = new Set([
  'files', 'search', 'read', 'outline', 'symbols', 'refs',
  'graph', 'bridges', 'history', 'diff', 'slice', 'unit', 'unitCallers', 'diagnostics', 'stageEdit',
])
export const GRAPH_OPS = new Set(['dependencies', 'dependents', 'impact', 'pathBetween'])
export const TRANSFORM_OPS = new Set(['filter', 'project', 'limit', 'stagedEdits', 'count', 'distinct', 'groupBy', 'sortBy', 'top', 'aggregate', 'join'])
const STAGE_EDIT_STEP_KEYS = new Set([
  'target', 'replace', 'symbol', 'nearLine', 'wrap',
  'insertBefore', 'insertAfter', 'appendArg', 'appendParam',
])

const FILTER_OP_BY_SYMBOL: Record<string, string> = {
  '==': 'eq',
  '!=': 'ne',
  '~=': 'contains',
  '^=': 'prefix',
}

export const BATCH_READ_EXAMPLE = 'read(["a.ts:1-30","b.ts#render"])'
export const BATCH_DIFF_EXAMPLE = 'diff("worktree", paths=["a.ts","b.ts"], includePatch=true)'
export const DSL_EXAMPLE = `${BATCH_READ_EXAMPLE} or search(["TODO","FIXME"], path="src", after=1, limit=20)`

type TokenKind = 'ident' | 'string' | 'number' | 'op' | 'punct' | 'eof'
interface Token {
  kind: TokenKind
  value: string
  pos: number
}

function syntaxError(message: string, pos?: number): Error {
  const at = pos !== undefined ? ` at column ${pos + 1}` : ''
  return new Error(`EPARAM: ${message}${at}. Example: ${DSL_EXAMPLE}`)
}

function tokenize(source: string): Token[] {
  const tokens: Token[] = []
  let i = 0
  const length = source.length
  while (i < length) {
    const ch = source[i]!
    if (ch === ' ' || ch === '\t' || ch === '\r' || ch === '\n') {
      i++
      continue
    }
    const start = i
    if (ch === '"' || ch === "'") {
      const quote = ch
      i++
      let out = ''
      let closed = false
      while (i < length) {
        const c = source[i]!
        if (c === quote) {
          i++
          closed = true
          break
        }
        if (c === '\\') {
          i++
          if (i >= length) throw syntaxError('unterminated escape in string literal', start)
          const esc = source[i]!
          if (esc === 'n') { out += '\n'; i++ }
          else if (esc === 'r') { out += '\r'; i++ }
          else if (esc === 't') { out += '\t'; i++ }
          else if (esc === '0') { out += '\0'; i++ }
          else if (esc === '\\') { out += '\\'; i++ }
          else if (esc === '"') { out += '"'; i++ }
          else if (esc === "'") { out += "'"; i++ }
          else if (esc === 'u') {
            const hex = source.slice(i + 1, i + 5)
            if (!/^[0-9a-fA-F]{4}$/.test(hex)) throw syntaxError('invalid \\uXXXX escape', i)
            out += String.fromCharCode(parseInt(hex, 16))
            i += 5
          } else {
            // Preserve regex/path escapes such as \d, \s, \w, \. literally.
            out += '\\' + esc
            i++
          }
          continue
        }
        out += c
        i++
      }
      if (!closed) throw syntaxError('unterminated string literal', start)
      tokens.push({ kind: 'string', value: out, pos: start })
      continue
    }
    const two = source.slice(i, i + 2)
    if (two === '==' || two === '!=' || two === '~=' || two === '^=') {
      tokens.push({ kind: 'op', value: two, pos: start })
      i += 2
      continue
    }
    if ('()[]{},:=|'.includes(ch)) {
      tokens.push({ kind: 'punct', value: ch, pos: start })
      i++
      continue
    }
    if ((ch >= '0' && ch <= '9') || (ch === '-' && i + 1 < length && source[i + 1]! >= '0' && source[i + 1]! <= '9')) {
      i++
      while (i < length && source[i]! >= '0' && source[i]! <= '9') i++
      if (i < length && source[i] === '.' && i + 1 < length && source[i + 1]! >= '0' && source[i + 1]! <= '9') {
        i++
        while (i < length && source[i]! >= '0' && source[i]! <= '9') i++
      }
      tokens.push({ kind: 'number', value: source.slice(start, i), pos: start })
      continue
    }
    if (/[A-Za-z_]/.test(ch)) {
      i++
      while (i < length && /[A-Za-z0-9_.-]/.test(source[i]!)) i++
      tokens.push({ kind: 'ident', value: source.slice(start, i), pos: start })
      continue
    }
    throw syntaxError(`unexpected character ${JSON.stringify(ch)}`, start)
  }
  tokens.push({ kind: 'eof', value: '', pos: length })
  return tokens
}

function expandReadFileShorthand(entry: unknown, stepIndex: number, position: number): unknown {
  if (typeof entry !== 'string') return entry
  const trimmed = entry.trim()
  if (!trimmed) return { path: entry }
  // Parse trailing line/head/tail shorthands before `#` splitting so filenames
  // containing `#` (e.g. `notes#1.md:1-10`) keep their path intact.
  const head = /^(.+):head:(\d+)$/.exec(trimmed)
  if (head) {
    const count = Number(head[2])
    if (!Number.isSafeInteger(count) || count < 1) {
      throw syntaxError(`steps[${stepIndex}] (read) files[${position}] head count must be a positive integer; use file:head:N`)
    }
    return { path: head[1], startLine: 1, endLine: count }
  }
  const tail = /^(.+):tail:(\d+)$/.exec(trimmed)
  if (tail) {
    const count = Number(tail[2])
    if (!Number.isSafeInteger(count) || count < 1) {
      throw syntaxError(`steps[${stepIndex}] (read) files[${position}] tail count must be a positive integer; use file:tail:N`)
    }
    throw syntaxError(`steps[${stepIndex}] (read) files[${position}] (${JSON.stringify(trimmed)}) uses :tail:N, which is only supported for single-file reads; use read(${JSON.stringify(trimmed)})`)
  }
  const range = /^(.+):([1-9]\d*)-([1-9]\d*)$/.exec(trimmed)
  if (range) {
    return { path: range[1], startLine: Number(range[2]), endLine: Number(range[3]) }
  }
  const single = /^(.+):([1-9]\d*)$/.exec(trimmed)
  if (single) {
    const line = Number(single[2])
    return { path: single[1], startLine: line, endLine: line }
  }
  const hash = trimmed.lastIndexOf('#')
  if (hash > 0 && hash < trimmed.length - 1) {
    const suffix = trimmed.slice(hash + 1)
    if (!/[\\/]/.test(suffix)) {
      return { path: trimmed.slice(0, hash), symbol: suffix }
    }
  }
  return { path: trimmed }
}

class Parser {
  private readonly tokens: Token[]
  private index = 0

  constructor(tokens: Token[]) {
    this.tokens = tokens
  }

  private peek(offset = 0): Token {
    return this.tokens[this.index + offset] ?? this.tokens[this.tokens.length - 1]!
  }

  private consume(): Token {
    const token = this.peek()
    if (token.kind !== 'eof') this.index++
    return token
  }

  private isPunct(value: string, offset = 0): boolean {
    const token = this.peek(offset)
    return token.kind === 'punct' && token.value === value
  }

  private expectPunct(value: string): Token {
    const token = this.peek()
    if (token.kind === 'punct' && token.value === value) return this.consume()
    throw syntaxError(`expected ${JSON.stringify(value)}, got ${token.kind === 'eof' ? 'end of query' : JSON.stringify(token.value)}`, token.pos)
  }

  parsePipeline(): QueryStep[] {
    if (this.peek().kind === 'eof') {
      throw syntaxError('query must be a nonempty ProjectForge pipeline')
    }
    const steps: QueryStep[] = []
    steps.push(this.parseStep(steps.length))
    while (this.isPunct('|')) {
      this.consume()
      steps.push(this.parseStep(steps.length))
    }
    if (this.peek().kind !== 'eof') {
      const token = this.peek()
      throw syntaxError(`unexpected token ${JSON.stringify(token.value)}; separate pipeline steps with "|"`, token.pos)
    }
    return steps
  }

  private parseStep(stepIndex: number): QueryStep {
    const nameToken = this.peek()
    if (nameToken.kind !== 'ident') {
      throw syntaxError(`steps[${stepIndex}] must start with an operation name`, nameToken.pos)
    }
    this.consume()
    const op = nameToken.value.startsWith('q.') ? nameToken.value.slice(2) : nameToken.value
    if (!SOURCE_OPS.has(op) && !TRANSFORM_OPS.has(op) && !GRAPH_OPS.has(op)) {
      throw syntaxError(
        `unknown query operation ${JSON.stringify(op)} at steps[${stepIndex}]. Use ${[...SOURCE_OPS, ...GRAPH_OPS, ...TRANSFORM_OPS].join(', ')}`,
        nameToken.pos,
      )
    }
    const hasParens = this.isPunct('(')
    if (op === 'stagedEdits' || op === 'count') {
      if (hasParens) {
        this.expectPunct('(')
        if (!this.isPunct(')')) {
          throw syntaxError(`steps[${stepIndex}] (${op}) takes no arguments`, this.peek().pos)
        }
        this.expectPunct(')')
      }
      return { op }
    }
    if (op === 'limit') return this.parseLimit(stepIndex, hasParens)
    if (op === 'distinct' || op === 'groupBy') return { ...this.parseProject(stepIndex, hasParens), op }
    if (op === 'join' || op === 'aggregate' || op === 'sortBy' || op === 'top' || GRAPH_OPS.has(op)) {
      return this.parseAnalysis(op, stepIndex)
    }
    if (op === 'project') return this.parseProject(stepIndex, hasParens)
    if (op === 'filter') return this.parseFilter(stepIndex, hasParens)
    return this.parseSource(op, stepIndex, hasParens)
  }

  private parseAnalysis(op: string, index: number): QueryStep {
    this.expectPunct('(')
    const args: Data = Object.create(null)
    if (op === 'join') {
      // A single read-only source. Never recursively parse another pipeline.
      const token = this.consume()
      const source = token.value.replace(/^q\./, '')
      if (token.kind !== 'ident' || !['files', 'search', 'outline', 'symbols', 'refs', 'graph', 'unit', 'unitCallers', 'slice'].includes(source) || !this.isPunct('(')) {
        throw syntaxError('join expects one read-only lookup, e.g. join(symbols("run"), on=path)', token.pos)
      }
      args.source = this.parseSource(source, index, true)
      if (!this.isPunct(')')) this.expectPunct(',')
    }
    const positional = op === 'sortBy' ? ['field'] : op === 'top' ? ['count']
      : op === 'pathBetween' ? ['from', 'to'] : GRAPH_OPS.has(op) ? ['target'] : []
    let named = false
    while (!this.isPunct(')')) {
      let key: string | undefined
      if (this.peek().kind === 'ident' && this.isPunct('=', 1)) {
        named = true
        key = this.consume().value
        this.consume()
      } else if (!named) key = positional.shift()
      const token = this.peek()
      if (!key) throw syntaxError(op + ' expects key=value arguments', token.pos)
      const field = op === 'aggregate' || ['field', 'by', 'on', 'right'].includes(key)
      const value = field && token.kind === 'ident' ? this.consume().value : this.parseValue()
      assignUnique(args, key, value, index, op, token.pos)
      if (!this.isPunct(',')) break
      this.consume()
    }
    this.expectPunct(')')
    return { op, args }
  }

  private parseLimit(stepIndex: number, hasParens: boolean): QueryStep {
    if (!hasParens) throw syntaxError(`steps[${stepIndex}] (limit) requires a count, e.g. limit(20)`, this.peek().pos)
    this.expectPunct('(')
    let count: unknown
    if (this.peek().kind === 'ident' && this.isPunct('=', 1)) {
      const key = this.consume()
      if (key.value !== 'count') throw syntaxError(`steps[${stepIndex}] (limit) only accepts count`, key.pos)
      this.consume()
      count = this.parseValue()
    } else {
      count = this.parseValue()
    }
    if (this.isPunct(',')) this.consume()
    this.expectPunct(')')
    if (typeof count !== 'number' || !Number.isInteger(count)) {
      throw syntaxError(`steps[${stepIndex}] (limit) count must be an integer`)
    }
    return { op: 'limit', count }
  }

  private parseProject(stepIndex: number, hasParens: boolean): QueryStep {
    if (!hasParens) throw syntaxError(`steps[${stepIndex}] (project) requires field names, e.g. project(path, line, text)`, this.peek().pos)
    this.expectPunct('(')
    let fields: unknown[] = []
    if (this.isPunct(')')) {
      this.consume()
      return { op: 'project', fields: [] }
    }
    if (this.peek().kind === 'ident' && this.isPunct('=', 1)) {
      const key = this.consume()
      if (key.value !== 'fields') throw syntaxError(`steps[${stepIndex}] (project) only accepts fields`, key.pos)
      this.consume()
      const value = this.parseValue()
      if (!Array.isArray(value)) throw syntaxError(`steps[${stepIndex}] (project) fields must be an array`)
      fields = value
      if (this.isPunct(',')) this.consume()
      this.expectPunct(')')
    } else if (this.isPunct('[')) {
      const value = this.parseArray()
      fields = value
      if (this.isPunct(',')) this.consume()
      this.expectPunct(')')
    } else {
      while (!this.isPunct(')')) {
        const token = this.peek()
        if (token.kind === 'ident' || token.kind === 'string') {
          this.consume()
          fields.push(token.value)
        } else {
          throw syntaxError(`steps[${stepIndex}] (project) expects field names`, token.pos)
        }
        if (this.isPunct(',')) {
          this.consume()
          if (this.isPunct(')')) break
        } else {
          break
        }
      }
      this.expectPunct(')')
    }
    if (fields.some(item => typeof item !== 'string')) {
      throw syntaxError(`steps[${stepIndex}] (project) fields must be strings`)
    }
    return { op: 'project', fields: fields as string[] }
  }

  private parseFilter(stepIndex: number, hasParens: boolean): QueryStep {
    if (!hasParens) {
      throw syntaxError(`steps[${stepIndex}] (filter) requires a predicate, e.g. filter(kind == "function")`, this.peek().pos)
    }
    this.expectPunct('(')
    if (this.isPunct(')')) {
      throw syntaxError(`steps[${stepIndex}] (filter) requires a predicate`, this.peek().pos)
    }
    let where: Data
    // Form 1: filter(exists(field)) or filter(exists("field"))
    if (this.peek().kind === 'ident' && this.peek().value === 'exists' && this.isPunct('(', 1)) {
      this.consume()
      this.expectPunct('(')
      const fieldToken = this.peek()
      if (fieldToken.kind !== 'ident' && fieldToken.kind !== 'string') {
        throw syntaxError(`steps[${stepIndex}] (filter) exists() requires a field name`, fieldToken.pos)
      }
      this.consume()
      this.expectPunct(')')
      where = { field: fieldToken.value, op: 'exists' }
    } else if ((this.peek().kind === 'ident' || this.peek().kind === 'string') && this.peek(1).kind === 'op') {
      // Form 2: infix filter(field == value) / != / ~= / ^=
      const fieldToken = this.consume()
      const opToken = this.consume()
      const rhs = this.parseValue()
      where = { field: fieldToken.value, op: FILTER_OP_BY_SYMBOL[opToken.value] }
      if (typeof rhs === 'string') where.value = rhs
      else where.valueJson = JSON.stringify(rhs)
    } else if (this.isPunct('{')) {
      // Form 3: filter({field: ..., op: ..., value: ...})
      where = this.parseObject()
    } else if (this.peek().kind === 'ident' && this.isPunct('=', 1)) {
      // Form 4: filter(where={...}) or filter(field="...", op="...", value=...)
      const named = this.parseNamedArgsOnly(stepIndex, 'filter')
      if (Object.hasOwn(named, 'where')) {
        if (Object.keys(named).length !== 1 || !isRecord(named.where)) {
          throw syntaxError(`steps[${stepIndex}] (filter) where must be an object`)
        }
        where = { ...named.where }
      } else {
        where = named
      }
      if (Object.hasOwn(where, 'value') && typeof where.value !== 'string' && !Object.hasOwn(where, 'valueJson')) {
        where.valueJson = JSON.stringify(where.value)
        delete where.value
      }
    } else {
      throw syntaxError(`steps[${stepIndex}] (filter) expects field == value, exists(field), or field=..., op=..., value=...`, this.peek().pos)
    }
    if (this.isPunct(',')) this.consume()
    this.expectPunct(')')
    return { op: 'filter', where }
  }

  private parseNamedArgsOnly(stepIndex: number, op: string): Data {
    const out: Data = {}
    while (!this.isPunct(')')) {
      const keyToken = this.peek()
      if (keyToken.kind !== 'ident' || !this.isPunct('=', 1)) {
        throw syntaxError(`steps[${stepIndex}] (${op}) expects key=value arguments`, keyToken.pos)
      }
      this.consume()
      this.consume()
      if (Object.hasOwn(out, keyToken.value)) {
        throw syntaxError(`steps[${stepIndex}] (${op}) duplicate argument ${JSON.stringify(keyToken.value)}`, keyToken.pos)
      }
      out[keyToken.value] = this.parseValue()
      if (this.isPunct(',')) {
        this.consume()
        if (this.isPunct(')')) break
      } else {
        break
      }
    }
    return out
  }

  private parseSource(op: string, stepIndex: number, hasParens: boolean): QueryStep {
    if (!hasParens) return { op, args: {} }
    this.expectPunct('(')
    const args: Data = {}
    let positional: { value: unknown; pos: number } | undefined
    let argIndex = 0
    while (!this.isPunct(')')) {
      const isNamed = this.peek().kind === 'ident' && this.isPunct('=', 1)
      if (isNamed) {
        const keyToken = this.consume()
        this.consume()
        if (Object.hasOwn(args, keyToken.value)) {
          throw syntaxError(`steps[${stepIndex}] (${op}) duplicate argument ${JSON.stringify(keyToken.value)}`, keyToken.pos)
        }
        args[keyToken.value] = this.parseValue()
      } else {
        if (argIndex > 0) {
          throw syntaxError(`steps[${stepIndex}] (${op}) only accepts one positional argument; pass subsequent arguments as key=value`, this.peek().pos)
        }
        const pos = this.peek().pos
        positional = { value: this.parseValue(), pos }
      }
      argIndex++
      if (this.isPunct(',')) {
        this.consume()
        if (this.isPunct(')')) break
      } else {
        break
      }
    }
    this.expectPunct(')')

    if (positional !== undefined) {
      applyPositionalArg(op, stepIndex, args, positional.value, positional.pos)
    }
    normalizeCompiledSourceArgs(op, stepIndex, args)
    return { op, args }
  }

  private parseValue(): unknown {
    const token = this.peek()
    if (token.kind === 'string') {
      this.consume()
      return token.value
    }
    if (token.kind === 'number') {
      this.consume()
      const num = Number(token.value)
      if (!Number.isFinite(num)) throw syntaxError(`invalid number ${token.value}`, token.pos)
      return num
    }
    if (token.kind === 'ident') {
      if (token.value === 'true') { this.consume(); return true }
      if (token.value === 'false') { this.consume(); return false }
      if (token.value === 'null') { this.consume(); return null }
      throw syntaxError(`unexpected bare identifier ${JSON.stringify(token.value)}; quote strings with "..."`, token.pos)
    }
    if (this.isPunct('[')) return this.parseArray()
    if (this.isPunct('{')) return this.parseObject()
    throw syntaxError(`expected value, got ${token.kind === 'eof' ? 'end of query' : JSON.stringify(token.value)}`, token.pos)
  }

  private parseArray(): unknown[] {
    this.expectPunct('[')
    const items: unknown[] = []
    while (!this.isPunct(']')) {
      items.push(this.parseValue())
      if (this.isPunct(',')) {
        this.consume()
        if (this.isPunct(']')) break
      } else {
        break
      }
    }
    this.expectPunct(']')
    return items
  }

  private parseObject(): Data {
    this.expectPunct('{')
    const object: Data = {}
    while (!this.isPunct('}')) {
      const keyToken = this.peek()
      if (keyToken.kind !== 'ident' && keyToken.kind !== 'string') {
        throw syntaxError(`expected object property name`, keyToken.pos)
      }
      this.consume()
      this.expectPunct(':')
      if (Object.hasOwn(object, keyToken.value)) {
        throw syntaxError(`duplicate object key ${JSON.stringify(keyToken.value)}`, keyToken.pos)
      }
      object[keyToken.value] = this.parseValue()
      if (this.isPunct(',')) {
        this.consume()
        if (this.isPunct('}')) break
      } else {
        break
      }
    }
    this.expectPunct('}')
    return object
  }
}

function isRecord(value: unknown): value is Data {
  return typeof value === 'object' && value !== null && !Array.isArray(value)
}

function assignUnique(args: Data, key: string, value: unknown, stepIndex: number, op: string, pos: number): void {
  if (Object.hasOwn(args, key)) {
    throw syntaxError(`steps[${stepIndex}] (${op}) positional argument conflicts with named argument ${JSON.stringify(key)}`, pos)
  }
  args[key] = value
}

function applyPositionalArg(op: string, stepIndex: number, args: Data, value: unknown, pos: number): void {
  switch (op) {
    case 'files':
      if (typeof value !== 'string') throw syntaxError(`steps[${stepIndex}] (files) positional argument must be a glob string`, pos)
      assignUnique(args, 'glob', value, stepIndex, op, pos)
      return
    case 'search':
      if (Array.isArray(value)) assignUnique(args, 'patterns', value, stepIndex, op, pos)
      else if (typeof value === 'string') assignUnique(args, 'query', value, stepIndex, op, pos)
      else throw syntaxError(`steps[${stepIndex}] (search) positional argument must be a query string or patterns array`, pos)
      return
    case 'read':
      if (Array.isArray(value)) {
        assignUnique(args, 'files', value, stepIndex, op, pos)
        return
      }
      if (typeof value !== 'string') {
        throw syntaxError(`steps[${stepIndex}] (read) positional argument must be a target/path string or files array`, pos)
      }
      // If range/symbol options are passed alongside the file path, bind to `path`;
      // otherwise bind to `target` so `file:1-30`, `file:head:N`, `file:tail:N`, `file#sym` work.
      if (['offset', 'limit', 'tail', 'symbol'].some(key => Object.hasOwn(args, key))) {
        assignUnique(args, 'path', value, stepIndex, op, pos)
      } else {
        assignUnique(args, 'target', value, stepIndex, op, pos)
      }
      return
    case 'bridges':
      assignUnique(args, 'kind', value, stepIndex, op, pos)
      return
    case 'diagnostics':
      assignUnique(args, Array.isArray(value) ? 'files' : 'path', value, stepIndex, op, pos)
      return
    case 'outline':
      if (typeof value !== 'string') throw syntaxError(`steps[${stepIndex}] (outline) positional argument must be a file path`, pos)
      assignUnique(args, 'path', value, stepIndex, op, pos)
      return
    case 'symbols':
      if (typeof value !== 'string') throw syntaxError(`steps[${stepIndex}] (symbols) positional argument must be a symbol name`, pos)
      assignUnique(args, 'name', value, stepIndex, op, pos)
      return
    case 'refs':
      if (typeof value !== 'string') throw syntaxError(`steps[${stepIndex}] (refs) positional argument must be a symbol name or file#symbol target`, pos)
      assignUnique(args, value.includes('#') ? 'target' : 'name', value, stepIndex, op, pos)
      return
    case 'graph':
      if (Array.isArray(value)) assignUnique(args, 'files', value, stepIndex, op, pos)
      else if (typeof value === 'string') assignUnique(args, 'glob', value, stepIndex, op, pos)
      else throw syntaxError(`steps[${stepIndex}] (graph) positional argument must be a glob string or files array`, pos)
      return
    case 'history':
      if (typeof value !== 'number' || !Number.isInteger(value)) {
        throw syntaxError(`steps[${stepIndex}] (history) positional argument must be a batch integer`, pos)
      }
      assignUnique(args, 'batch', value, stepIndex, op, pos)
      return
    case 'diff':
      if (typeof value !== 'string') throw syntaxError(`steps[${stepIndex}] (diff) positional argument must be a target (bN, worktree, staged, head)`, pos)
      assignUnique(args, 'target', value, stepIndex, op, pos)
      return
    case 'slice':
      if (typeof value !== 'string') throw syntaxError(`steps[${stepIndex}] (slice) positional argument must be an entry path or file:line`, pos)
      assignUnique(args, 'entry', value, stepIndex, op, pos)
      return
    case 'unit':
    case 'unitCallers':
      if (typeof value !== 'string') throw syntaxError(`steps[${stepIndex}] (${op}) positional argument must be a file or file#symbol target`, pos)
      assignUnique(args, 'target', value, stepIndex, op, pos)
      return
    case 'stageEdit':
      if (typeof value !== 'string') throw syntaxError(`steps[${stepIndex}] (stageEdit) positional argument must be a file path`, pos)
      assignUnique(args, 'path', value, stepIndex, op, pos)
      return
  }
}

function normalizeCompiledSourceArgs(op: string, stepIndex: number, args: Data): void {
  if (op === 'read') {
    for (const field of ['path', 'target'] as const) {
      if (typeof args[field] === 'string' && !args[field].trim()) {
        throw syntaxError(`steps[${stepIndex}] (read) ${field} must not be blank; pass a file or omit it to fan out over previous rows`)
      }
    }
    if (Array.isArray(args.files)) {
      args.files = args.files.map((entry, position) => {
        const expanded = expandReadFileShorthand(entry, stepIndex, position)
        if (isRecord(expanded) && (typeof expanded.path !== 'string' || !expanded.path.trim())) {
          throw syntaxError(`steps[${stepIndex}] (read) files[${position}].path must not be blank`)
        }
        return expanded
      })
    }
  }
  if (op === 'stageEdit') {
    const flatStepKeys = Object.keys(args).filter(key => STAGE_EDIT_STEP_KEYS.has(key))
    if (flatStepKeys.length > 0) {
      if (Object.hasOwn(args, 'step')) {
        throw syntaxError(`steps[${stepIndex}] (stageEdit) cannot mix step={...} with flat step arguments (${flatStepKeys.join(', ')})`)
      }
      const step: Data = {}
      for (const key of flatStepKeys) {
        step[key] = args[key]
        delete args[key]
      }
      args.step = step
    }
  }
}

/** Parse a ProjectForge pipeline string into canonical Rust v2 query steps. */
export function parseQueryDsl(query: string): QueryStep[] {
  if (typeof query !== 'string' || !query.trim()) {
    throw syntaxError('query must be a nonempty ProjectForge pipeline')
  }
  const tokens = tokenize(query)
  return new Parser(tokens).parsePipeline()
}

/** Safe check used by host/dedup wrappers to identify single-step read queries. */
export function isSingleReadQuery(args: Record<string, unknown> | undefined): boolean {
  if (!args || typeof args.query !== 'string') return false
  try {
    const steps = parseQueryDsl(args.query)
    return steps.length === 1 && steps[0]?.op === 'read'
  } catch {
    return false
  }
}
