/**
 * forge_file: create/remove/move — the write-only file operations the old
 * ff_file owned (spec §1 cutover addition; hiding the built-in `write` is a
 * dead end without this). Backed by the sidecar's `fileops` method, which
 * enforces CAS revisions, no-clobber destinations and ledger batches.
 *
 * @module dsh-forge-ng/tools-file-ops
 */
import type { ParameterSchemaSpec } from '@deepseek-ai/dsh-tools'
import { workdirOf, type ForgeExec, type ToolFailure } from './exec.ts'
import { Sidecar } from '../src/sidecar.ts'
import { runRequest } from './requests.ts'
import type { DshLedgerServices } from './ledger-origin.ts'

const FILEOPS_PARAMETERS: ParameterSchemaSpec = {
  action: { type: 'string', required: true, enum: ['stat', 'copy', 'create', 'remove', 'move', 'copy_code', 'move_code', 'recover'], description: 'stat: hash/size/permissions without content. copy: raw bytes to absent destination. remove deletes a whole file; delete symbols with forge_edit. copy_code/move_code transfer text atomically. recover resumes an interrupted Forge transaction.' },
  path: { type: 'string', description: 'Target file, absolute or workspace-relative.' },
  content: { type: 'string', description: 'create only: literal UTF-8 text. Empty content creates an empty file.' },
  overwrite: { type: 'boolean', description: 'create only: allow replacing an existing file. Default false; move never clobbers.' },
  revision: { type: 'string', description: 'SHA-256 from stat/read. Required for copy/remove/move, optional for code transfer or create with overwrite.' },
  destination: { type: 'string', description: 'copy/move/code transfer destination.' },
  destinationRevision: { type: 'string', description: 'Code transfers: optional destination SHA-256 from stat/read, or "absent".' },
  sourceSymbol: { type: 'string', description: 'Code transfers: exact or qualified source symbol.' },
  omitLeadingComment: { type: 'boolean', description: 'Code transfers by sourceSymbol: true leaves the leading comment behind. Default false.' },
  fromLines: { type: 'string', description: 'Code transfers: source line range such as L10-20; exclusive with sourceSymbol.' },
  destinationAnchor: { type: 'string', description: 'Code transfers: exactly one destination selector: after:<line> (after:0 means file start), before:<line>, afterSymbol:<qualified-name>, or beforeSymbol:<qualified-name>.' },
  indent: { type: 'string', enum: ['auto', 'none'], description: 'Code transfers: match destination indentation or preserve the source indentation.' },
  reason: { type: 'string', description: 'Required for copy/create/remove/move/copy_code/move_code. stat and recover do not use reason.' },
  teamTaskId: { type: 'string', description: 'Optional DSH Team task ID. A unique in-progress task owned by this Agent is selected automatically.' },
}

const FILEOPS_SCHEMA = {
  type: 'object',
  additionalProperties: false,
  properties: {
    status: { type: 'string', required: true },
    action: { type: 'string' },
    batch: { type: 'integer' },
    path: { type: 'string' },
    revision: { type: 'string' },
    bytes: { type: 'integer' },
    created: { type: 'boolean' },
    overwritten: { type: 'boolean' },
    parentsMade: { type: 'boolean' },
    removed: { type: 'boolean' },
    moved: { type: 'boolean' },
    copied: { type: 'boolean' },
    exists: { type: 'boolean' },
    readonly: { type: 'boolean' },
    modifiedMs: { type: 'integer' },
    mode: { type: 'integer' },
    destination: { type: 'string' },
    files: { type: 'array', items: { type: 'string' } },
    restored: { type: 'array', items: { type: 'string' } },
    notes: { type: 'array', items: { type: 'string' } },
  },
} as const

const TRANSFERS = ['copy_code', 'move_code'] as const
const ACTIONS_BY_FIELD: Record<string, readonly string[]> = {
  content: ['create'],
  overwrite: ['create'],
  revision: ['create', 'copy', 'remove', 'move', ...TRANSFERS],
  destination: ['copy', 'move', ...TRANSFERS],
  destinationRevision: TRANSFERS,
  sourceSymbol: TRANSFERS,
  omitLeadingComment: TRANSFERS,
  fromLines: TRANSFERS,
  destinationAnchor: TRANSFERS,
  indent: TRANSFERS,
}

function normalizeFileOpsArgs(input: Record<string, unknown>): Record<string, unknown> {
  const args = { ...input }
  if (args.action === 'stat' || args.action === 'recover') {
    delete args.reason
    delete args.teamTaskId
    if (args.action === 'recover') delete args.path
  }
  // A provider can pick either legal indent enum. Do not drop nonempty
  // content, destination paths or revision constraints on a different action.
  if (!ACTIONS_BY_FIELD.indent.includes(String(args.action))) delete args.indent
  return args
}

export function createFileOpsTool(sidecar: Sidecar, ledgerServices?: DshLedgerServices) {
  return {
    name: 'forge_file',
    description: 'File stat/copy/create/remove/move/copy_code/move_code/recover: copy/remove/move require source revision; copy/create/remove/move/copy_code/move_code require reason. Code transfers need a destination anchor and source symbol or line range. recover resumes a pending transaction after DSH authorizes its target paths.',
    parameters: FILEOPS_PARAMETERS,
    hygiene: {
      normalize: normalizeFileOpsArgs,
      keepEmptyWhen: (args: Record<string, unknown>) => args.action === 'create' ? ['content'] : [],
    },
    output: { schema: FILEOPS_SCHEMA, render: renderStored },
    isConcurrencySafe: (args?: Record<string, unknown>) => args?.action === 'stat',
    async execute(args: Record<string, unknown>, exec: ForgeExec | undefined) {
      try {
        validateActionParameters(args)
        const anchor = parseDestinationAnchor(args.destinationAnchor)
        const { rendered, value } = await runRequest(sidecar, {
          method: 'fileops',
          root: workdirOf(exec),
          action: args.action,
          ...(args.path !== undefined ? { path: args.path } : {}),
          ...(args.content !== undefined ? { content: args.content } : {}),
          ...(args.action === 'create' && args.overwrite === true ? { overwrite: true } : {}),
          ...(args.revision !== undefined ? { revision: args.revision } : {}),
          ...(args.destinationRevision !== undefined ? { destinationRevision: args.destinationRevision } : {}),
          ...(args.sourceSymbol !== undefined ? { sourceSymbol: args.sourceSymbol } : {}),
          ...(args.omitLeadingComment === true ? { includeLeadingComment: false } : {}),
          ...(args.fromLines !== undefined ? { fromLines: args.fromLines } : {}),
          ...anchor,
          ...(ACTIONS_BY_FIELD.indent.includes(String(args.action)) && args.indent !== undefined ? { indent: args.indent } : {}),
          ...(args.destination !== undefined ? { destination: args.destination } : {}),
          ...(args.reason !== undefined ? { reason: args.reason } : {}),
          ...(args.teamTaskId !== undefined ? { teamTaskId: args.teamTaskId } : {}),
        }, exec, ledgerServices)
        renderedByValue.set(value, rendered)
        return value
      } catch (error) {
        const failure: ToolFailure = { error: error instanceof Error ? error.message : String(error) }
        return failure
      }
    },
  } as const
}

function validateActionParameters(args: Record<string, unknown>): void {
  const action = String(args.action ?? '')
  for (const [field, actions] of Object.entries(ACTIONS_BY_FIELD)) {
    if ((field === 'overwrite' || field === 'omitLeadingComment') && args[field] === false) continue
    if (field === 'indent' && args.indent === 'auto' && !actions.includes(action)) continue
    if (field in args && !actions.includes(action)) {
      throw new Error(`${field} is only valid for action=${actions.join(' or action=')}`)
    }
  }
  if (args.omitLeadingComment === true && !args.sourceSymbol) {
    throw new Error('omitLeadingComment requires sourceSymbol')
  }
  if ((action === 'copy_code' || action === 'move_code') && args.destinationAnchor === undefined) {
    throw new Error('destinationAnchor is required for code transfers')
  }
}

function parseDestinationAnchor(value: unknown): Record<string, unknown> {
  if (typeof value !== 'string' || value.trim() === '') return {}
  const anchor = value.trim()
  const line = /^(after|before):(0|[1-9]\d*)$/.exec(anchor)
  if (line) {
    const number = Number(line[2])
    if (!Number.isSafeInteger(number) || (line[1] === 'before' && number === 0)) {
      throw new Error('destinationAnchor line must be a positive safe integer, except after:0')
    }
    return line[1] === 'after' ? { after: number } : { before: number }
  }
  const symbol = /^(afterSymbol|beforeSymbol):(.+)$/.exec(anchor)
  if (symbol && symbol[2].trim() !== '') return { [symbol[1]]: symbol[2].trim() }
  throw new Error('destinationAnchor must be after:<line>, before:<line>, afterSymbol:<qualified-name>, or beforeSymbol:<qualified-name>')
}

/** Shared with the other factories; kept here to avoid a circular module. */
const renderedByValue = new WeakMap<object, string>()
function renderStored(_args: unknown, value: Record<string, unknown>): Array<{ type: 'text'; text: string }> {
  return [{ type: 'text', text: renderedByValue.get(value) ?? JSON.stringify(value) }]
}
