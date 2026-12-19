import type { ParameterSchemaSpec, ValueSchemaSpec } from '@deepseek-ai/dsh-tools'
import { workdirOf, type ForgeExec } from './exec.ts'
import type { Sidecar } from './sidecar.ts'
import { runRequest } from './requests.ts'
import type { DshLedgerServices } from './ledger-origin.ts'

// Each tool has one targeting language. The deployed provider's strict schema
// converter rejects object unions, so a discriminated union is not portable.
const EDIT_OPTIONS: ParameterSchemaSpec = {
  reason: { type: 'string', description: 'Required on commit; omitted for dryRun.' },
  dryRun: { type: 'boolean', description: 'Preview without writing files, ledger or tickets. Default false.' },
  teamTaskId: { type: 'string', description: 'Optional active Team task ID; auto-selected when unique.' },
  receipt: { type: 'string', enum: ['summary', 'diff'], description: 'summary by default; diff appends hunks.' },
  allowSyntaxErrors: { type: 'boolean', description: 'Allow syntax errors. Default false.' },
}

function editFiles(steps: ValueSchemaSpec): ParameterSchemaSpec {
  return {
    files: { type: 'array', required: true, description: '1-10 files, 1-50 steps each; atomic, using original snapshots.', items: {
      type: 'object', additionalProperties: false, properties: {
        path: { type: 'string', required: true, description: 'Absolute or workspace-relative file.' },
        steps: { type: 'array', required: true, items: steps },
        revision: { type: 'string', description: 'Optional SHA-256 from forge_read; mismatch aborts the batch.' },
      },
    } },
  }
}

const TEXT_STEP: ValueSchemaSpec = { type: 'object', additionalProperties: false, properties: {
  find: { type: 'string', required: true, description: 'Existing text from forge_read; include enough context to identify one match.' },
  text: { type: 'string', required: true, description: 'Replacement text; empty deletes the match.' },
} }

const LINE_STEP: ValueSchemaSpec = { type: 'object', additionalProperties: false, properties: {
  target: { type: 'string', required: true, description: 'Absolute selector: lines:10-20, lines:10, or before:10. Ranges are inclusive; before inserts at a boundary.' },
  text: { type: 'string', required: true, description: 'Replacement or inserted text; empty deletes ranges, not insertions.' },
  expect: { type: 'string', description: 'Expected first line or insertion anchor; re-anchor within 20 lines if moved.' },
} }

export const EDIT_OUTPUT_SCHEMA = {
  type: 'object', additionalProperties: false,
  properties: {
    status: { type: 'string', required: true },
    batch: { type: 'integer' }, applied: { type: 'integer' }, dryRun: { type: 'boolean' },
    wouldApply: { type: 'integer' }, planRevision: { type: 'string' }, matched: { type: 'integer' },
    filesMatched: { type: 'integer' }, skipped: { type: 'integer' },
    files: { type: 'array', items: { type: 'object', additionalProperties: true } },
    ticket: { type: 'string' }, file: { type: 'string' },
    reports: { type: 'array', items: { type: 'object', additionalProperties: true } },
    reason: { type: 'string' }, candidates: { type: 'array', items: { type: 'object', additionalProperties: true } },
    diff: { type: 'object', additionalProperties: true }, notes: { type: 'array', items: { type: 'string' } },
  },
} as const

function editOptions(args: Record<string, unknown>): Record<string, unknown> {
  return {
    ...(args.reason !== undefined ? { reason: args.reason } : {}),
    ...(args.dryRun !== undefined ? { dryRun: args.dryRun } : {}),
    ...(args.teamTaskId !== undefined ? { teamTaskId: args.teamTaskId } : {}),
    ...(args.receipt !== undefined ? { receipt: args.receipt } : {}),
    ...(args.allowSyntaxErrors === true ? { revertOnSyntaxError: false } : {}),
  }
}

function nativeFiles(args: Record<string, unknown>, step: (value: Record<string, unknown>, location: string) => Record<string, unknown>) {
  if (!Array.isArray(args.files) || args.files.length < 1 || args.files.length > 10) throw new Error('files must contain 1-10 entries; use [{path, steps:[...]}] even for one file')
  return args.files.map((file, i) => {
    if (typeof file.path !== 'string' || !file.path.trim()) throw new Error(`files[${i}].path must name a file`)
    if (!Array.isArray(file.steps) || file.steps.length < 1 || file.steps.length > 50) throw new Error(`files[${i}].steps must contain 1-50 edits`)
    return { path: file.path, steps: file.steps.map((value: Record<string, unknown>, j: number) => step(value, `files[${i}].steps[${j}]`)),
      ...(typeof file.revision === 'string' && file.revision.trim() ? { revision: file.revision } : {}) }
  })
}

function editFactory(sidecar: Sidecar, ledgerServices: DshLedgerServices | undefined, spec: {
  name: string; description: string; parameters: ParameterSchemaSpec; argumentHelp: string
  request(args: Record<string, unknown>): Record<string, unknown>
}) {
  const { request, ...surface } = spec
  const rendered = new WeakMap<object, string>()
  return {
    ...surface,
    hygiene: { keepEmpty: ['text'] },
    output: { schema: EDIT_OUTPUT_SCHEMA, render: (_args: unknown, value: Record<string, unknown>) =>
      [{ type: 'text' as const, text: rendered.get(value) ?? JSON.stringify(value) }] },
    isConcurrencySafe: (args?: Record<string, unknown>) => args?.dryRun === true,
    async execute(args: Record<string, unknown>, exec: ForgeExec | undefined) {
      try {
        if (args.dryRun !== true && (typeof args.reason !== 'string' || !args.reason.trim())) {
          throw new Error(`reason is required when committing ${spec.name}; add a short explanation, or set dryRun:true to preview without writing`)
        }
        const target = request(args)
        const response = await runRequest(sidecar, {
          method: 'edit', root: workdirOf(exec), ...target, ...editOptions(args),
        }, exec, ledgerServices)
        rendered.set(response.value, response.rendered)
        return response.value
      } catch (error) { return { error: error instanceof Error ? error.message : String(error) } }
    },
  }
}

export function createEditTool(sidecar: Sidecar, _execProps: unknown, ledgerServices?: DshLedgerServices) {
  return editFactory(sidecar, ledgerServices, {
    name: 'forge_edit',
    description: 'Atomically replace known text in 1-10 files. Example: {"files":[{"path":"a.ts","steps":[{"find":"old","text":"new"}]}],"reason":"rename"}. Empty text deletes; use forge_edit_lines for absolute lines. Ambiguous matches return a ticket.',
    parameters: {
      ...editFiles(TEXT_STEP),
      match: { type: 'string', enum: ['block', 'literal', 'inline'], description: 'block (default) matches whole lines with indent tolerance; literal is exact; inline matches within one line.' },
      ...EDIT_OPTIONS,
    },
    argumentHelp: 'forge_edit uses {files:[{path,steps:[{find,text}],revision?}],match?:"block"|"literal"|"inline",reason?}. Use text:"" to delete. For numbered lines use forge_edit_lines; for a symbol use forge_edit_symbol. Remove old path/steps/edit/content/sourceSymbol top-level fields and step start/end/inline/replaceWith fields.',
    request: args => ({
      match: args.match === 'inline' ? 'block' : args.match ?? 'block',
      files: nativeFiles(args, (step, location) => {
        if (typeof step.find !== 'string' || !step.find.trim()) throw new Error(`${location}.find must contain existing text from forge_read`)
        if (typeof step.text !== 'string') throw new Error(`${location}.text is required; use an empty string to delete the match`)
        if (args.match === 'inline' && /[\r\n]/.test(step.find)) throw new Error(`${location}.find must be one line for match=inline; use block for whole lines or literal for exact multiline text`)
        return { find: step.find, replaceWith: step.text, ...(args.match === 'inline' ? { inline: true } : {}) }
      }),
    }),
  })
}

export function createEditLinesTool(sidecar: Sidecar, ledgerServices?: DshLedgerServices) {
  return editFactory(sidecar, ledgerServices, {
    name: 'forge_edit_lines',
    description: 'Atomically edit absolute line ranges. Example: {"files":[{"path":"a.ts","steps":[{"target":"lines:10-20","text":"new"}]}],"reason":"update"}. Coordinates use the original snapshot; use forge_edit for text matches.',
    parameters: { ...editFiles(LINE_STEP), ...EDIT_OPTIONS },
    argumentHelp: 'forge_edit_lines uses {files:[{path,steps:[{target:"lines:10-20"|"lines:10"|"before:10",text,expect?}],revision?}],reason?}. text:"" deletes a range. Text matching uses forge_edit; symbol operations use forge_edit_symbol.',
    request: args => ({ files: nativeFiles(args, (step, location) => {
      const target = typeof step.target === 'string' ? step.target.trim() : ''
      const range = /^lines:([1-9]\d*)(?:-([1-9]\d*))?$/.exec(target)
      const insertion = /^before:([1-9]\d*)$/.exec(target)
      const start = Number(range?.[1] ?? insertion?.[1]), end = Number(range?.[2] ?? range?.[1])
      if ((!range && !insertion) || !Number.isSafeInteger(start) || range && (!Number.isSafeInteger(end) || end < start)) {
        throw new Error(`${location}.target=${JSON.stringify(target)} must be lines:<first>-<last>, lines:<line>, or before:<line>; absolute line numbers start at 1 and last must be >= first. Re-read the intended range; a line count is not an end line.`)
      }
      if (typeof step.text !== 'string' || insertion && !step.text.length) throw new Error(`${location}.text is required; only lines: ranges accept empty text for deletion`)
      return { ...(range ? { start, end } : { after: start - 1 }), text: step.text,
        ...(typeof step.expect === 'string' && step.expect.length ? { expect: step.expect } : {}) }
    }) }),
  })
}

export function createEditSymbolTool(sidecar: Sidecar, ledgerServices?: DshLedgerServices) {
  return editFactory(sidecar, ledgerServices, {
    name: 'forge_edit_symbol',
    description: 'Replace/delete one exact qualified symbol, or insert before/after its definition. Get the qualified name with forge_symbols. Example: {"path":"a.ts","symbol":"helper","operation":"replace","text":"function helper() {}","reason":"update helper"}. Delete uses operation:"delete" and omits text.',
    parameters: {
      path: { type: 'string', required: true, description: 'File containing the definition.' },
      symbol: { type: 'string', required: true, description: 'Exact qualified name from forge_symbols, including enclosing type when needed.' },
      operation: { type: 'string', required: true, enum: ['replace', 'delete', 'insert_before', 'insert_after'] },
      text: { type: 'string', description: 'New definition or inserted text. Required and nonempty except for delete, which omits it.' },
      revision: { type: 'string', description: 'Optional SHA-256 from forge_read; mismatch refuses the edit.' },
      ...EDIT_OPTIONS,
    },
    argumentHelp: 'forge_edit_symbol uses {path,symbol,operation:"replace"|"delete"|"insert_before"|"insert_after",text?,revision?,reason?}. Replace/insert require nonempty text; delete omits text. Steps and file batches use forge_edit or forge_edit_lines.',
    request: args => {
      if (typeof args.path !== 'string' || !args.path.trim() || typeof args.symbol !== 'string' || !args.symbol.trim()) throw new Error('path and an exact qualified symbol are required; obtain the name with forge_symbols')
      if (args.operation === 'delete') {
        if (args.text !== undefined && args.text !== '') throw new Error('operation=delete takes no text; use replace to supply a new definition')
      } else if (typeof args.text !== 'string' || !args.text.trim()) throw new Error('replace/insert require nonempty text; use operation=delete to remove a symbol')
      return { path: args.path, sourceSymbol: args.symbol, edit: args.operation,
        ...(args.operation !== 'delete' ? { content: args.text } : {}),
        ...(args.revision !== undefined ? { revision: args.revision } : {}) }
    },
  })
}
