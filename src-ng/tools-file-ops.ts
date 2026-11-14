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
import { Sidecar, SidecarCallError } from './sidecar.ts'

const FILEOPS_PARAMETERS: ParameterSchemaSpec = {
  action: { type: 'string', required: true, enum: ['create', 'remove', 'move'], description: 'create: write new file (parents auto-made); remove: delete with CAS revision; move: rename, no-clobber destination.' },
  path: { type: 'string', description: 'Target file, absolute or workspace-relative.' },
  content: { type: 'string', description: 'create only: literal UTF-8 text.' },
  overwrite: { type: 'boolean', description: 'create/move: allow replacing an existing destination. Default false.' },
  revision: { type: 'string', description: 'remove/move: required SHA-256 from forge_read; mismatch refuses.' },
  destination: { type: 'string', description: 'move only: target path; must not exist unless overwrite.' },
  reason: { type: 'string', description: 'Why; recorded in the ledger. Required.' },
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
    notes: { type: 'array', items: { type: 'string' } },
  },
} as const

export function createFileOpsTool(sidecar: Sidecar) {
  return {
    name: 'forge_file',
    description: 'File create/remove/move with ledger records: create makes parents and refuses existing targets unless overwrite; remove/move require the revision from forge_read (CAS). Symbol edits use forge_edit; source reading is forge_read. If a later action is already fully determined, also author <forge_edg>{...}</forge_edg> in reply text beside this call per the HarnessMM author protocol.',
    parameters: FILEOPS_PARAMETERS,
    output: { schema: FILEOPS_SCHEMA, render: renderStored },
    isConcurrencySafe: () => false,
    async execute(args: Record<string, unknown>, exec: ForgeExec | undefined) {
      try {
        const { rendered, value } = await sidecar.run({
          method: 'fileops',
          root: workdirOf(exec),
          action: args.action,
          ...(args.path !== undefined ? { path: args.path } : {}),
          ...(args.content !== undefined ? { content: args.content } : {}),
          ...(args.overwrite !== undefined ? { overwrite: args.overwrite } : {}),
          ...(args.revision !== undefined ? { revision: args.revision } : {}),
          ...(args.destination !== undefined ? { destination: args.destination } : {}),
          ...(args.reason !== undefined ? { reason: args.reason } : {}),
        }, exec?.signal)
        renderedByValue.set(value, rendered)
        return value
      } catch (error) {
        const failure: ToolFailure = { error: error instanceof SidecarCallError ? error.message : String(error) }
        return failure
      }
    },
  } as const
}

/** Shared with the other factories; kept here to avoid a circular module. */
const renderedByValue = new WeakMap<object, string>()
function renderStored(_args: unknown, value: Record<string, unknown>): Array<{ type: 'text'; text: string }> {
  return [{ type: 'text', text: renderedByValue.get(value) ?? JSON.stringify(value) }]
}
