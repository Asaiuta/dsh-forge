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
import { runRequest } from './requests.ts'

const FILEOPS_PARAMETERS: ParameterSchemaSpec = {
  action: { type: 'string', required: true, enum: ['stat', 'copy', 'create', 'remove', 'move'], description: 'stat: hash/size/permissions without content. copy: raw bytes to absent destination. create: UTF-8 file (parents auto-made). remove/move require source revision.' },
  path: { type: 'string', description: 'Target file, absolute or workspace-relative.' },
  content: { type: 'string', description: 'create only: literal UTF-8 text.' },
  overwrite: { type: 'boolean', description: 'create only: allow replacing an existing file. Default false; move never clobbers.' },
  revision: { type: 'string', description: 'copy/remove/move: required source SHA-256 from stat/read; mismatch refuses.' },
  destination: { type: 'string', description: 'copy/move: destination must not exist.' },
  reason: { type: 'string', description: 'Required for mutations; recorded in the ledger. stat needs none.' },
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
    notes: { type: 'array', items: { type: 'string' } },
  },
} as const

export function createFileOpsTool(sidecar: Sidecar) {
  return {
    name: 'forge_file',
    description: 'File stat/copy/create/remove/move: stat returns SHA-256 and metadata without content; copy streams binary bytes to an absent destination. Mutations record ledger batches; copy/remove/move require source revision. Replacement preserves permissions/ACL while updating mtime.',
    parameters: FILEOPS_PARAMETERS,
    hygiene: { keepEmpty: ['content'] },
    output: { schema: FILEOPS_SCHEMA, render: renderStored },
    isConcurrencySafe: (args?: Record<string, unknown>) => args?.action === 'stat',
    async execute(args: Record<string, unknown>, exec: ForgeExec | undefined) {
      try {
        const { rendered, value } = await runRequest(sidecar, {
          method: 'fileops',
          root: workdirOf(exec),
          action: args.action,
          ...(args.path !== undefined ? { path: args.path } : {}),
          ...(args.content !== undefined ? { content: args.content } : {}),
          ...(args.overwrite !== undefined ? { overwrite: args.overwrite } : {}),
          ...(args.revision !== undefined ? { revision: args.revision } : {}),
          ...(args.destination !== undefined ? { destination: args.destination } : {}),
          ...(args.reason !== undefined ? { reason: args.reason } : {}),
        }, exec)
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
