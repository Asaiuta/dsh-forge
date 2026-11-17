/**
 * forge_govern: the discovery-pack stub. History/rollback/trace/project are
 * real capabilities but rare (measured 0.14 calls/session for trace), so they
 * stay out of the resident schema; this stub forwards every action to the
 * sidecar's govern methods.
 *
 * True dynamic schema mounting (DSH `tools_addition`, host selection semantics)
 * is a cutover step — see the spec §1. The stub already keeps the resident cost
 * at one lean schema while the actions work end-to-end.
 *
 * @module dsh-forge-ng/discovery
 */
import type { ParameterSchemaSpec } from '@deepseek-ai/dsh-tools'
import { workdirOf, type ForgeExec } from './exec.ts'
import { Sidecar, SidecarCallError } from './sidecar.ts'
import { runRequest } from './requests.ts'
import { selectGovernPack } from './govern-pack.ts'

const GOVERN_PARAMETERS: ParameterSchemaSpec = {
  action: { type: 'string', required: true, enum: ['discover', 'history', 'rollback', 'trace', 'project'], description: 'discover: list pack capabilities. history: ledger query. rollback: restore a recorded batch. trace: dependencies. project: private projects/tasks.' },
  // history
  batch: { type: 'integer', description: 'history/rollback: ledger batch number.' },
  pathContains: { type: 'string', description: 'history: list paths containing this substring.' },
  latest: { type: 'boolean', description: 'rollback: restore the latest batch.' },
  throughBatch: { type: 'integer', description: 'rollback: restore batches up to this number.' },
  dryRun: { type: 'boolean', description: 'rollback: preview without writing.' },
  // trace
  files: { type: 'array', items: { type: 'string' }, description: 'trace: files to analyze.' },
  view: { type: 'string', enum: ['dependencies'], description: 'trace: static dependency view.' },
  // project
  projectAction: { type: 'string', enum: ['create', 'task', 'list', 'get'], description: 'project operation; defaults list.' },
  project: { type: 'string', description: 'Project id for task/get.' },
  task: { type: 'string', description: 'project: task id.' },
  title: { type: 'string', description: 'project: create title.' },
}

const GOVERN_SCHEMA = {
  type: 'object',
  additionalProperties: true,
  properties: {
    status: { type: 'string' },
    action: { type: 'string' },
    payload: { type: 'object', additionalProperties: true },
    error: { type: 'string' },
  },
} as const

export function createGovernTool(sidecar: Sidecar) {
  return {
    name: 'forge_govern',
    description: 'Governance pack: action=discover mounts full schemas for history/rollback/trace/project on the next step (this call itself already runs the action); any action also selects the pack. action=discover lists capabilities and performs no file action.',
    parameters: GOVERN_PARAMETERS,
    output: { schema: GOVERN_SCHEMA, render: (_args: unknown, value: { rendered?: string }) => [{ type: 'text' as const, text: value.rendered ?? JSON.stringify(value) }] },
    isConcurrencySafe: () => false,
    async execute(args: Record<string, unknown>, exec: ForgeExec | undefined) {
      const action = String(args.action ?? 'discover')
      // Any govern call selects the pack: the four full schemas mount via the
      // host's conditional registration and become visible on the NEXT model
      // step (host selection semantics — selection performs no file action).
      selectGovernPack(exec?.agent)
      try {
        const { rendered, value } = await runRequest(sidecar, {
          method: action,
          ...(action === 'project' ? { action: args.projectAction ?? 'list' } : {}),
          root: workdirOf(exec),
          ...(args.batch !== undefined ? { batch: args.batch } : {}),
          ...(args.pathContains !== undefined ? { pathContains: args.pathContains } : {}),
          ...(args.latest !== undefined ? { latest: args.latest } : {}),
          ...(args.throughBatch !== undefined ? { throughBatch: args.throughBatch } : {}),
          ...(args.dryRun !== undefined ? { dryRun: args.dryRun } : {}),
          ...(args.files !== undefined ? { files: args.files } : {}),
          ...(args.view !== undefined ? { view: args.view } : {}),
          ...(args.project !== undefined ? { project: args.project } : {}),
          ...(args.task !== undefined ? { task: args.task } : {}),
          ...(args.title !== undefined ? { title: args.title } : {}),
        }, exec)
        // rendered rides in the value here: the governance stub returns one-off
        // shapes, so the WeakMap convention buys nothing on this path.
        return { ...value, rendered }
      } catch (error) {
        return { status: 'error', error: error instanceof SidecarCallError ? error.message : String(error) }
      }
    },
  } as const
}
