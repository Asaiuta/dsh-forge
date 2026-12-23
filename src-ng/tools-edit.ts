import type { ParameterSchemaSpec } from '@deepseek-ai/dsh-tools'
import { workdirOf, type ForgeExec } from './exec.ts'
import type { Sidecar } from '../src/sidecar.ts'
import { runRequest } from './requests.ts'
import type { DshLedgerServices } from './ledger-origin.ts'

// The host strict converter rejects object unions. One closed step schema
// keeps mutually exclusive targeting modes explicit in nativeStep.
const EDIT_PARAMETERS: ParameterSchemaSpec = {
  files: { type: 'array', items: {
    type: 'object', additionalProperties: false, properties: {
      path: { type: 'string', required: true },
      revision: { type: 'string' },
      steps: { type: 'array', required: true, items: { type: 'object', additionalProperties: false, properties: {
        find: { type: 'string' }, text: { type: 'string' },
        target: { type: 'string', description: 'lines:M[-N], before:M, after:eof, before/after:symbol:Name.' },
        expect: { type: 'string' }, drift: { type: 'integer' },
        symbol: { type: 'string' },
        operation: { type: 'string', enum: ['none', 'replace', 'delete', 'insert_before', 'insert_after'] },
        scope: { type: 'string', enum: ['full', 'body'] },
        nearLine: { type: 'integer' },
      } } },
    },
  } },
  match: { type: 'string', enum: ['block', 'literal', 'inline'] },
  replace: { type: 'object', additionalProperties: false, properties: {
    path: { type: 'string', required: true }, pattern: { type: 'string', required: true }, replacement: { type: 'string', required: true },
    glob: { type: 'array', items: { type: 'string' } }, maxReplacements: { type: 'integer' }, maxFiles: { type: 'integer' },
  } },
  reason: { type: 'string' },
  capsuleId: { type: 'string' },
  dryRun: { type: 'boolean' },
  teamTaskId: { type: 'string' },
  receipt: { type: 'string', enum: ['summary', 'diff'] },
  allowSyntaxErrors: { type: 'boolean' },
}

type Data = Record<string, unknown>

function normalizeEditStep(input: Data): Data {
  if (!input || typeof input !== 'object' || Array.isArray(input)) return input
  const step: Data = { ...input }
  for (const key of ['find', 'target', 'symbol', 'expect']) {
    if (step[key] === '') delete step[key]
  }
  if (step.nearLine === 0) delete step.nearLine
  if (step.operation === 'none') delete step.operation
  // scope only applies to symbol replace; drop enum placeholders in other modes.
  if (step.operation !== 'replace') delete step.scope
  // drift only applies to line targets with expect; drop integer placeholders otherwise.
  if (step.target === undefined || step.expect === undefined) delete step.drift
  return step
}

function normalizeEditArgs(input: Data): Data {
  const args: Data = { ...input }
  if (args.replace && typeof args.replace === 'object' && !Array.isArray(args.replace)) {
    const replace: Data = { ...(args.replace as Data) }
    if (Array.isArray(replace.glob) && replace.glob.length === 0) delete replace.glob
    if (replace.maxReplacements === 0) delete replace.maxReplacements
    if (replace.maxFiles === 0) delete replace.maxFiles
    if (replace.path === '' && replace.pattern === '' && replace.replacement === '' && replace.glob === undefined) {
      delete args.replace
    } else {
      args.replace = replace
    }
  }
  if (Array.isArray(args.files)) {
    const normalizedFiles = args.files.map((file: unknown) => {
      if (!file || typeof file !== 'object' || Array.isArray(file)) return file
      const entry: Data = { ...(file as Data) }
      if (typeof entry.revision === 'string' && !entry.revision.trim()) delete entry.revision
      if (Array.isArray(entry.steps)) entry.steps = entry.steps.map(step => normalizeEditStep(step as Data))
      return entry
    })
    args.files = normalizedFiles
    const steps = normalizedFiles.flatMap(file =>
      file && typeof file === 'object' && !Array.isArray(file) && Array.isArray((file as Data).steps)
        ? (file as Data).steps as Data[]
        : [],
    )
    // Only find steps use literal/inline matching. When a batch has no find steps
    // (pure target/symbol steps), drop padded match fillers so it defaults to block.
    if (steps.length > 0 && steps.every(step => step.find === undefined)) {
      delete args.match
    }
  } else {
    delete args.match
  }
  if (args.allowSyntaxErrors === false) delete args.allowSyntaxErrors
  if (typeof args.capsuleId === 'string' && args.dryRun === false) delete args.dryRun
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
    ...(args.teamTaskId !== undefined ? { teamTaskId: args.teamTaskId } : {}),
    ...(args.receipt === 'diff' ? { receipt: 'diff' } : {}),
    ...(args.allowSyntaxErrors === true ? { revertOnSyntaxError: false } : {}),
  }
}

function nativeStep(step: Data, location: string, match: string): Data {
  const { find, symbol, operation, nearLine, text } = step
  const modes = [find, step.target, operation].filter(value => value !== undefined)
  if (modes.length !== 1) throw new Error(location + ' requires exactly one of find, target, or symbol with operation')
  if (symbol !== undefined && (typeof symbol !== 'string' || !symbol.trim())) throw new Error(location + '.symbol must be an exact qualified name')
  if (nearLine !== undefined && (typeof nearLine !== 'number' || !Number.isSafeInteger(nearLine) || nearLine < 1 || nearLine > 0xFFFFFFFF)) {
    throw new Error(location + '.nearLine must be a positive 1-based line number')
  }
  if (step.target === undefined && (step.expect !== undefined || step.drift !== undefined)) throw new Error(location + ' uses expect/drift without a line target')
  if (operation === undefined && step.scope !== undefined) throw new Error(location + ' uses scope without a symbol operation')
  if (find !== undefined) {
    if (typeof find !== 'string' || !find.trim()) throw new Error(location + '.find must contain existing text from Query read')
    if (typeof text !== 'string') throw new Error(location + '.text is required. Use an empty string to delete the match')
    if (match === 'literal' && nearLine !== undefined) throw new Error(location + '.nearLine requires block or inline matching')
    if (match !== 'block' && symbol !== undefined) throw new Error(location + '.symbol requires match=block')
    if (match === 'inline' && /[\r\n]/.test(find)) throw new Error(location + '.find must be one line for match=inline')
    return { find, replaceWith: text, ...(typeof symbol === 'string' ? { symbol: symbol.trim() } : {}),
      ...(nearLine !== undefined ? { nearLine } : {}), ...(match === 'inline' ? { inline: true } : {}) }
  }
  if (match !== 'block') throw new Error(location + ' requires match=block')
  if (operation !== undefined) {
    if (typeof symbol !== 'string') throw new Error(location + '.symbol is required for a symbol operation')
    if (step.scope === 'body' && operation !== 'replace') throw new Error('scope=body requires operation=replace')
    if (operation === 'delete') {
      if (text !== undefined && text !== '') throw new Error('operation=delete takes no text')
    } else if (typeof text !== 'string' || !text.trim()) throw new Error('replace/insert require nonempty text. Use operation=delete to remove a symbol')
    return { symbol: symbol.trim(), operation, ...(nearLine !== undefined ? { nearLine } : {}),
      ...(step.scope !== undefined ? { scope: step.scope } : {}), ...(operation !== 'delete' ? { text } : {}) }
  }
  if (symbol !== undefined) throw new Error(location + ' cannot mix symbol with target. Use before:symbol:Name or after:symbol:Name')
  const target = typeof step.target === 'string' ? step.target.trim() : ''
  const range = /^lines:([1-9]\d*)(?:-([1-9]\d*))?$/.exec(target)
  const insertion = /^before:([1-9]\d*)$/.exec(target)
  const anchor = /^(before|after):symbol:(.+)$/.exec(target)
  if (anchor) {
    if (!anchor[2].trim() || typeof step.text !== 'string' || !step.text.length || step.expect !== undefined || step.drift !== undefined) throw new Error(location + ' requires a fixed symbol name and insertion text without expect or drift')
    return { [anchor[1] + 'Symbol']: anchor[2].trim(), text: step.text, ...(step.nearLine !== undefined ? { nearLine: step.nearLine } : {}) }
  }
  if (step.nearLine !== undefined) throw new Error(location + '.nearLine requires a symbol anchor')
  if (step.drift !== undefined && (!Number.isInteger(step.drift) || Number(step.drift) < 0 || Number(step.drift) > 200 || !step.expect)) throw new Error(location + '.drift requires expect and an integer from 0 to 200')
  const append = target === 'after:eof'
  const start = Number(range?.[1] ?? insertion?.[1]), end = Number(range?.[2] ?? range?.[1])
  if ((!range && !insertion && !append) || (!append && (!Number.isSafeInteger(start) || range && (!Number.isSafeInteger(end) || end < start)))) {
    throw new Error(`${location}.target=${JSON.stringify(target)} must be lines:<first>-<last>, lines:<line>, before:<line>, or after:eof; absolute line numbers start at 1 and last must be >= first. Re-read the intended range; a line count is not an end line.`)
  }
  if (typeof step.text !== 'string' || (insertion || append) && !step.text.length) throw new Error(`${location}.text is required; only lines: ranges accept empty text for deletion`)
  if (append && typeof step.expect === 'string' && step.expect.length) throw new Error(`${location}.expect cannot be combined with after:eof`)
  return { ...(append ? { append: true } : range ? { start, end } : { after: start - 1 }), text: step.text,
    ...(step.drift !== undefined ? { drift: step.drift } : {}),
    ...(typeof step.expect === 'string' && step.expect.length ? { expect: step.expect } : {}) }
}

function plan(args: Data): Data {
  const { capsuleId, files, replace } = args
  if ([capsuleId, files, replace].filter(v => v !== undefined).length !== 1) {
    throw new Error('forge_edit requires exactly one of files, replace or capsuleId. A capsuleId commit accepts no file selectors or edit steps')
  }
  if (args.reason !== undefined && (typeof args.reason !== 'string' || !args.reason.trim())) {
    throw new Error('reason must be a nonempty string when supplied. Omit it to stage a capsule')
  }
  if (typeof capsuleId === 'string') {
    if (!args.reason) throw new Error('reason is required to commit an edit capsule')
    if (args.match !== undefined || args.allowSyntaxErrors || args.dryRun) throw new Error('capsuleId commit accepts no match, dryRun or syntax override')
    return { capsuleId: capsuleId.trim() }
  }
  if (replace) {
    const spec = replace as Data
    if (args.match !== undefined) throw new Error('replace uses literal matching. Omit match')
    if (typeof spec.path !== 'string' || !spec.path.trim()) throw new Error('replace.path is required')
    if (typeof spec.pattern !== 'string' || !spec.pattern.length) throw new Error('replace.pattern must be nonempty')
    if (typeof spec.replacement !== 'string') throw new Error('replacement is required and may be empty')
    return { path: spec.path, pattern: spec.pattern, replacement: spec.replacement,
      ...(spec.glob !== undefined ? { glob: spec.glob } : {}),
      ...(spec.maxReplacements ? { maxReplacements: spec.maxReplacements } : {}),
      ...(spec.maxFiles ? { maxFiles: spec.maxFiles } : {}) }
  }
  if (!Array.isArray(files) || files.length < 1 || files.length > 64) throw new Error('files must contain 1-64 entries')
  const match = String(args.match ?? 'block')
  return { match: match === 'inline' ? 'block' : match, files: files.map((file, i) => {
    if (typeof file.path !== 'string' || !file.path.trim()) throw new Error('files[' + i + '].path must name a file')
    if (!Array.isArray(file.steps) || file.steps.length < 1 || file.steps.length > 100) throw new Error('files[' + i + '].steps must contain 1-100 edits')
    if (file.revision === 'absent' && file.steps.length === 1 && file.steps[0].target === 'before:1' && file.steps[0].text === '') {
      throw new Error(`files[${i}].steps[0].text is required. For an empty file use forge_file with action="create" and content="" (file_ops).`)
    }
    return { path: file.path, steps: file.steps.map((step: Data, j: number) => nativeStep(step, 'files[' + i + '].steps[' + j + ']', match)),
      ...(typeof file.revision === 'string' && file.revision.trim() ? { revision: file.revision } : {}) }
  }) }
}

export function createEditTool(sidecar: Sidecar, _execProps: unknown, ledgerServices?: DshLedgerServices) {
  const rendered = new WeakMap<object, string>()
  return {
    name: 'forge_edit',
    description: 'Disjoint edits, literal replace or capsuleId. Default block. Empty text deletes. Omit reason to stage. Use read revision or SHA-256. Create with revision="absent", target="before:1", nonempty text. Example: {"files":[{"path":"a.ts","steps":[{"find":"x","text":"y"}]}],"reason":"rename"}.',
    parameters: EDIT_PARAMETERS,
    argumentHelp: [
      'forge_edit uses files with steps {find,text}, {target,text} or {symbol,operation,text?}. Literal/inline require find. Only symbol replace accepts scope="body".',
      'Create with {"files":[{"path":"new.ts","revision":"absent","steps":[{"target":"before:1","text":"export {}"}]}],"reason":"add module"}. Use forge_file create for empty files.',
      'Alternatively use replace (20 files by default, max 64) or commit a 15-minute capsule with capsuleId and reason. dryRun only previews.',
    ].join(' '),
    hygiene: { normalize: normalizeEditArgs, keepEmptyWhen: (args: Data) => args.reason === '' ? [] : ['reason'] },
    output: { schema: EDIT_OUTPUT_SCHEMA, render: (_args: unknown, value: Data) =>
      [{ type: 'text' as const, text: rendered.get(value) ?? JSON.stringify(value) }] },
    isConcurrencySafe: (args?: Data) => args?.dryRun === true,
    async execute(args: Data, exec: ForgeExec | undefined) {
      try {
        const response = await runRequest(sidecar, {
          method: 'edit', root: workdirOf(exec), ...plan(args), ...editOptions(args),
        }, exec, ledgerServices)
        rendered.set(response.value, response.rendered)
        return response.value
      } catch (error) { return { error: error instanceof Error ? error.message : String(error) } }
    },
  }
}
