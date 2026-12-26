import type { ParameterSchemaSpec } from '@deepseek-ai/dsh-tools'
import { workdirOf, type ForgeExec } from './exec.ts'
import type { Sidecar } from './sidecar.ts'
import { runEditRequest } from './requests.ts'
import type { DshLedgerServices } from './ledger-origin.ts'

// The host strict converter rejects object unions. One closed step schema
// keeps text, line, symbol, and text-anchored operation modes explicit in nativeStep.
const EDIT_PARAMETERS: ParameterSchemaSpec = {
  files: { type: 'array', required: true, items: {
    type: 'object', additionalProperties: false, properties: {
      path: { type: 'string', required: true },
      revision: { type: 'string' },
      steps: { type: 'array', required: true, description: 'Choose one per step: find+text, target+text, symbol+operation, or find+operation for text-anchored edits. Omit unused fields or use null.', items: { type: 'object', additionalProperties: false, properties: {
        find: { type: 'string', description: 'Existing text. Use text to replace/delete, or operation=insert_before/insert_after to insert around this text.' },
        text: { type: 'string', description: 'Required except for symbol delete. Empty deletes a match/range or writes an empty file.' },
        target: { type: 'string', description: 'lines:M[-N], before:M, after:eof, before:symbol:Name, after:symbol:Name or file. No find or symbol field.' },
        expect: { type: 'string', description: 'Anchor text for lines:M[-N] or before:M only.' },
        drift: { type: 'integer', description: 'With expect: 0–200 lines (0 = exact). Otherwise omit or use 0.' },
        symbol: { type: 'string', description: 'Qualified name for operation, or optional scope for block find.' },
        operation: { type: 'string', description: 'Use none for ordinary find/target edits. With symbol, use replace/replace_body/delete/insert_before/insert_after; with find, use replace/delete/insert_before/insert_after.', enum: ['none', 'replace', 'replace_body', 'delete', 'insert_before', 'insert_after'] },
        nearLine: { type: 'integer', description: '1-based hint for block/inline find, symbol operations or symbol anchors. For line/file/EOF targets omit or use 0.' },
      } } },
    },
  } },
  match: { type: 'string', description: 'Default block. literal and inline require find in every step.', enum: ['block', 'literal', 'inline'] },
  reason: { type: 'string' },
  dryRun: { type: 'boolean' },
  receipt: { type: 'string', enum: ['summary', 'diff'] },
  allowSyntaxErrors: { type: 'boolean' },
}

type Data = Record<string, unknown>

function normalizeEditStep(input: Data): Data {
  if (!input || typeof input !== 'object' || Array.isArray(input)) return input
  const step: Data = { ...input }
  for (const key of ['find', 'target', 'symbol', 'operation', 'nearLine', 'drift']) {
    const value = step[key]
    if (typeof value === 'string' && !value.trim()) delete step[key]
  }
  if (step.operation === 'none') delete step.operation
  if (step.nearLine === 0) delete step.nearLine
  // A whitespace anchor can match a blank line. Zero drift pins it exactly.
  if (step.expect === '') delete step.expect
  if (step.drift === 0 && step.expect === undefined) delete step.drift
  return step
}

function normalizeEditArgs(input: Data): Data {
  const args: Data = { ...input }
  if (Array.isArray(args.files)) {
    args.files = args.files.map((file: unknown) => {
      if (!file || typeof file !== 'object' || Array.isArray(file)) return file
      const entry: Data = { ...(file as Data) }
      if (typeof entry.revision === 'string' && !entry.revision.trim()) delete entry.revision
      if (Array.isArray(entry.steps)) entry.steps = entry.steps.map(step => normalizeEditStep(step as Data))
      return entry
    })
  }
  if (args.allowSyntaxErrors === false) delete args.allowSyntaxErrors
  return args
}

export const EDIT_OUTPUT_SCHEMA = {
  type: 'object', additionalProperties: false,
  properties: {
    status: { type: 'string', required: true },
    written: { type: 'boolean' },
    batch: { type: 'integer' }, applied: { type: 'integer' }, dryRun: { type: 'boolean' },
    wouldApply: { type: 'integer' }, planRevision: { type: 'string' }, matched: { type: 'integer' },
    filesMatched: { type: 'integer' }, skipped: { type: 'integer' },
    files: { type: 'array', items: { type: 'object', additionalProperties: true } },
    ticket: { type: 'string' }, file: { type: 'string' },
    reports: { type: 'array', items: { type: 'object', additionalProperties: true } },
    diagnostics: { type: 'array', items: { type: 'object', additionalProperties: true } },
    reason: { type: 'string' }, capsuleId: { type: 'string' }, staged: { type: 'object', additionalProperties: true },
    ambiguities: { type: 'array', items: { type: 'object', additionalProperties: true } },
    candidates: { type: 'array', items: { type: 'object', additionalProperties: true } },
    diff: { type: 'object', additionalProperties: true }, notes: { type: 'array', items: { type: 'string' } },
  },
} as const

function editOptions(args: Record<string, unknown>): Record<string, unknown> {
  return {
    ...(args.reason !== undefined ? { reason: args.reason } : {}),
    ...(args.dryRun === true ? { dryRun: true } : {}),
    ...(args.receipt === 'diff' ? { receipt: 'diff' } : {}),
    ...(args.allowSyntaxErrors === true ? { revertOnSyntaxError: false } : {}),
  }
}

function joinInsertedText(before: string, after: string): string {
  if (!before || !after || before.endsWith('\n') || after.startsWith('\n')) return before + after
  return before + '\n' + after
}

function findOperationReplacement(find: string, operation: string, text: unknown, location: string): string {
  if (operation === 'delete') {
    if (text !== undefined && text !== '') throw new Error(location + '.operation=delete takes no text')
    return ''
  }
  if (typeof text !== 'string') throw new Error(location + '.text is required for a find operation')
  if (operation === 'replace') return text
  if (operation === 'insert_before') {
    if (!text.trim()) throw new Error(location + '.text must be nonempty for operation=insert_before')
    return joinInsertedText(text, find)
  }
  if (operation === 'insert_after') {
    if (!text.trim()) throw new Error(location + '.text must be nonempty for operation=insert_after')
    return joinInsertedText(find, text)
  }
  throw new Error(location + '.operation=' + JSON.stringify(operation) + ' requires symbol; find supports replace, delete, insert_before, or insert_after')
}

function nativeStep(step: Data, location: string, match: string): Data {
  const { find, symbol, operation, nearLine, text } = step
  const hasFind = find !== undefined
  const hasTarget = step.target !== undefined
  const hasOperation = operation !== undefined
  if (hasFind && hasTarget || hasTarget && hasOperation || !hasFind && !hasTarget && !hasOperation) {
    throw new Error(location + ' requires exactly one edit mode: find, target, or symbol with operation. Do not combine target with find/operation; use operation="none" for ordinary find/target edits.')
  }
  if (hasFind && hasOperation && symbol !== undefined) {
    throw new Error(location + ' cannot combine find with symbol operation; use either find+text/operation or symbol+operation')
  }
  if (symbol !== undefined && (typeof symbol !== 'string' || !symbol.trim())) throw new Error(location + '.symbol must be an exact qualified name')
  if (nearLine !== undefined && (typeof nearLine !== 'number' || !Number.isSafeInteger(nearLine) || nearLine < 1 || nearLine > 0xFFFFFFFF)) {
    throw new Error(location + '.nearLine must be a positive 1-based line number')
  }
  if (step.target === undefined && (step.expect !== undefined || step.drift !== undefined)) throw new Error(location + ' uses expect/drift without a line target')
  if (find !== undefined) {
    if (typeof find !== 'string' || !find.trim()) throw new Error(location + '.find must contain existing text from Query read')
    if (match === 'literal' && nearLine !== undefined) throw new Error(location + '.nearLine requires block or inline matching')
    if (match !== 'block' && symbol !== undefined) throw new Error(location + '.symbol requires match=block')
    if (match === 'inline' && /[\r\n]/.test(find)) throw new Error(location + '.find must be one line for match=inline')
    if (operation !== undefined) {
      if (typeof operation !== 'string') throw new Error(location + '.operation must be a string')
      const anchor = match === 'block' && find.endsWith('\n') ? find.slice(0, -1) : find
      return { find: anchor, replaceWith: findOperationReplacement(anchor, operation, text, location),
        ...(nearLine !== undefined ? { nearLine } : {}), ...(match === 'inline' ? { inline: true } : {}) }
    }
    if (typeof text !== 'string') throw new Error(location + '.text is required. Use an empty string to delete the match')
    return { find, replaceWith: text, ...(typeof symbol === 'string' ? { symbol: symbol.trim() } : {}),
      ...(nearLine !== undefined ? { nearLine } : {}), ...(match === 'inline' ? { inline: true } : {}) }
  }
  if (match !== 'block') throw new Error(location + ' requires match=block')
  if (operation !== undefined) {
    if (typeof symbol !== 'string') throw new Error(location + '.symbol is required for a symbol operation')
    if (operation === 'replace_body') {
      if (typeof text !== 'string' || !text.trim()) throw new Error('replace/insert require nonempty text. Use operation=delete to remove a symbol')
      return { symbol: symbol.trim(), operation: 'replace', scope: 'body', ...(nearLine !== undefined ? { nearLine } : {}), text }
    }
    if (operation === 'delete') {
      if (text !== undefined && text !== '') throw new Error('operation=delete takes no text')
    } else if (typeof text !== 'string' || !text.trim()) throw new Error('replace/insert require nonempty text. Use operation=delete to remove a symbol')
    return { symbol: symbol.trim(), operation, ...(nearLine !== undefined ? { nearLine } : {}),
      ...(operation !== 'delete' ? { text } : {}) }
  }
  if (symbol !== undefined) throw new Error(location + ' cannot mix symbol with target. Use before:symbol:Name or after:symbol:Name')
  const target = typeof step.target === 'string' ? step.target.trim() : ''
  if (target === 'file') {
    if (typeof step.text !== 'string') throw new Error(location + '.text is required for target=file; use an empty string to write an empty file')
    if (step.expect !== undefined || step.drift !== undefined) throw new Error(location + '.expect/drift cannot be combined with target=file')
    if (step.nearLine !== undefined) throw new Error(location + '.nearLine cannot be combined with target=file')
    return { op: 'file', text: step.text }
  }
  const range = /^lines:([1-9]\d*)(?:-([1-9]\d*))?$/.exec(target)
  const insertion = /^before:([1-9]\d*)$/.exec(target)
  const anchor = /^(before|after):symbol:(.+)$/.exec(target)
  if (anchor) {
    if (!anchor[2].trim() || typeof step.text !== 'string' || !step.text.length || step.expect !== undefined || step.drift !== undefined) {
      throw new Error(location + ' requires a fixed symbol name and insertion text without expect or drift')
    }
    return { [anchor[1] + 'Symbol']: anchor[2].trim(), text: step.text, ...(step.nearLine !== undefined ? { nearLine: step.nearLine } : {}) }
  }
  if (step.nearLine !== undefined) throw new Error(location + '.nearLine requires a symbol anchor for target edits. Omit it or use 0 for absolute lines and EOF.')
  if (step.drift !== undefined && (!Number.isInteger(step.drift) || Number(step.drift) < 0 || Number(step.drift) > 200 || !step.expect)) throw new Error(location + '.drift requires expect and an integer from 0 to 200')
  const append = target === 'after:eof'
  const start = Number(range?.[1] ?? insertion?.[1]), end = Number(range?.[2] ?? range?.[1])
  if ((!range && !insertion && !append) || (!append && (!Number.isSafeInteger(start) || range && (!Number.isSafeInteger(end) || end < start)))) {
    throw new Error(`${location}.target=${JSON.stringify(target)} must be lines:<first>-<last>, lines:<line>, before:<line>, after:eof, or file; absolute line numbers start at 1 and last must be >= first.`)
  }
  const emptyCreate = insertion && start === 1 && step.text === ''
  if (typeof step.text !== 'string' || ((insertion || append) && !step.text.length && !emptyCreate)) {
    throw new Error(`${location}.text is required; only lines: ranges, target="file", and empty-file creation (revision="absent", target="before:1") accept empty text`)
  }
  if (append && typeof step.expect === 'string' && step.expect.length) throw new Error(`${location}.expect cannot be combined with after:eof`)
  return { ...(append ? { append: true } : range ? { start, end } : { after: start - 1 }), text: step.text,
    ...(step.drift !== undefined ? { drift: step.drift } : {}),
    ...(typeof step.expect === 'string' && step.expect.length ? { expect: step.expect } : {}) }
}

function plan(args: Data): Data {
  const { files } = args
  if (args.reason !== undefined && (typeof args.reason !== 'string' || !args.reason.trim())) {
    throw new Error('reason must be a nonempty string when supplied. Omit it to stage a capsule')
  }
  if (!Array.isArray(files) || files.length < 1 || files.length > 64) throw new Error('files must contain 1-64 entries')
  const match = String(args.match ?? 'block')
  return { match: match === 'inline' ? 'block' : match, files: files.map((file, i) => {
    if (typeof file.path !== 'string' || !file.path.trim()) throw new Error('files[' + i + '].path must name a file')
    if (!Array.isArray(file.steps) || file.steps.length < 1 || file.steps.length > 100) throw new Error('files[' + i + '].steps must contain 1-100 edits')
    for (const [j, step] of (file.steps as Data[]).entries()) {
      if (typeof step.target === 'string' && step.target.trim() === 'before:1' && step.text === '' && !(file.revision === 'absent' && file.steps.length === 1)) {
        throw new Error(`files[${i}].steps[${j}] empty insertion text is only valid for creating a new file with revision="absent", target="before:1" and a single step. Use operation=delete to remove existing text.`)
      }
    }
    return { path: file.path, steps: file.steps.map((step: Data, j: number) => nativeStep(step, 'files[' + i + '].steps[' + j + ']', match)),
      ...(typeof file.revision === 'string' && file.revision.trim() ? { revision: file.revision } : {}) }
  }) }
}

export function createEditTool(sidecar: Sidecar, _execProps: unknown, ledgerServices?: DshLedgerServices) {
  const rendered = new WeakMap<object, string>()
  return {
    name: 'forge_edit',
    description: 'Disjoint atomic edits. Per step choose {find,text}, {target,text}, {symbol,operation,text?}, or {find,operation,text?} for text-anchored insert/replace/delete. Omit unused fields (or use "", 0, operation="none"). Omit reason to stage a capsule (commit with forge_ops commit). Use read revision or SHA-256. Create with revision="absent", target="before:1" (empty text creates an empty file). Overwrite with target="file". Example: {"files":[{"path":"a.ts","steps":[{"find":"x","text":"y"}]}],"reason":"rename"}.',
    parameters: EDIT_PARAMETERS,
    argumentHelp: [
      'forge_edit uses files with steps {find,text}, {target,text}, {symbol,operation,text?} or find+operation for text-anchored insert/replace/delete. Literal/inline require find. Use operation="replace_body" to replace a symbol body.',
      'Create with {"files":[{"path":"new.ts","revision":"absent","steps":[{"target":"before:1","text":"export {}"}]}],"reason":"add module"}; use text="" for an empty file.',
      'Overwrite all contents with steps:[{"target":"file","text":"..."}]. dryRun only previews. Commit a staged capsule with forge_ops commit(capsuleId="...", reason="...").',
    ].join(' '),
    hygiene: { normalize: normalizeEditArgs, keepEmptyWhen: (args: Data) => args.reason === '' ? [] : ['reason'] },
    output: { schema: EDIT_OUTPUT_SCHEMA, render: (_args: unknown, value: Data) =>
      [{ type: 'text' as const, text: rendered.get(value) ?? JSON.stringify(value) }] },
    isConcurrencySafe: (args?: Data) => args?.dryRun === true,
    async execute(args: Data, exec: ForgeExec | undefined) {
      try {
        const response = await runEditRequest(sidecar, {
          root: workdirOf(exec), ...plan(args), ...editOptions(args),
        }, exec, ledgerServices)
        rendered.set(response.value, response.rendered)
        return response.value
      } catch (error) { return { error: error instanceof Error ? error.message : String(error) } }
    },
  }
}
