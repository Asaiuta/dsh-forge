import type { ParameterSchemaSpec } from '@deepseek-ai/dsh-tools'
import type { ForgeExec } from './exec.ts'
import { Sidecar } from './sidecar.ts'
import { runRequest } from './requests.ts'
import type { ArgHygiene } from './param-hygiene.ts'
import type { DshLedgerServices } from './ledger-origin.ts'

function forwarder(sidecar: Sidecar, method: string, ledgerServices?: DshLedgerServices) {
  return async (args: Record<string, unknown>, exec: ForgeExec | undefined) => {
    try {
      if (method === 'history') {
        for (const field of ['batch', 'limit']) {
          const value = args[field]
          if (typeof value === 'number' && (!Number.isSafeInteger(value) || value < 1)) {
            throw new Error(`${field} must be a positive safe integer`)
          }
        }
      }
      const { rendered, value } = await runRequest(sidecar, { method, ...args }, exec, ledgerServices)
      return { ...value, rendered }
    } catch (error) {
      return { status: 'error', error: error instanceof Error ? error.message : String(error) }
    }
  }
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

function renderGovern(_args: unknown, value: { rendered?: string }) {
  return [{ type: 'text' as const, text: value.rendered ?? JSON.stringify(value) }]
}

const HISTORY_PARAMETERS: ParameterSchemaSpec = {
  batch: { type: 'integer', description: 'Return this ledger batch with snapshot diff hunks. Use alone; omit limit and all listing filters.' },
  pathContains: { type: 'string', description: 'List batches touching paths containing this substring.' },
  keyword: { type: 'string', description: 'List batches whose reason matches this keyword.' },
  teamId: { type: 'string', description: 'Filter by DSH Team root Agent ID.' },
  teamTaskId: { type: 'string', description: 'Filter by DSH Team task ID.' },
  agentName: { type: 'string', description: 'Filter by DSH Agent name.' },
  parentAgentName: { type: 'string', description: 'Filter by direct parent Agent name.' },
  limit: { type: 'integer', description: 'Listing only: max batches (newest first), default 20. Omit or use 0 when batch is set.' },
}

const ROLLBACK_PARAMETERS: ParameterSchemaSpec = {
  rollbackMode: { type: 'string', required: true, enum: ['preview', 'apply'], description: 'preview returns a planRevision; apply requires that exact value from a matching preview.' },
  target: { type: 'string', required: true, description: 'One target: batch:<positive id>, latest, or through:<id>. through:0 is the initial state.' },
  planRevision: { type: 'string', description: 'Required for rollbackMode=apply. Copy the planRevision returned by preview.' },
  reason: { type: 'string', required: true, description: 'Why this rollback is needed; stored in the ledger.' },
  path: { type: 'string', description: 'Restrict the restore to ledger paths containing this substring; use forward slashes.' },
  teamTaskId: { type: 'string', description: 'Attribute the new rollback batch to this in-progress task owned by the current Agent.' },
}

const TRACE_PARAMETERS: ParameterSchemaSpec = {
  files: { type: 'array', required: true, items: { type: 'string' }, description: 'Files to analyze (absolute or workspace-relative).' },
}

export function createGovernanceTools(sidecar: Sidecar, ledgerServices?: DshLedgerServices) {
  const packs: Array<{ name: string; description: string; parameters: ParameterSchemaSpec; method: string; hygiene?: ArgHygiene }> = [
    { name: 'forge_history', method: 'history',
      description: 'Ledger query: filter batches by pathContains, keyword or DSH attribution; batch=N returns snapshot diff hunks.',
      parameters: HISTORY_PARAMETERS, hygiene: { zeroMeansAbsent: ['batch', 'limit'] } },
    { name: 'forge_rollback', method: 'rollback',
      description: 'Restore recorded ledger batches. Provide rollbackMode, target and reason; apply requires the matching preview planRevision.',
      parameters: ROLLBACK_PARAMETERS },
    { name: 'forge_trace', method: 'trace',
      description: 'Static dependency view over workspace files (imports/requires resolved to files).',
      parameters: TRACE_PARAMETERS },
  ]
  return packs.map(({ method, ...factory }) => ({
    ...factory,
    output: { schema: GOVERN_SCHEMA, render: renderGovern },
    isConcurrencySafe: () => false,
    execute: forwarder(sidecar, method, ledgerServices),
  }))
}
