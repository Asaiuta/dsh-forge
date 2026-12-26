/**
 * forge_query({ q }): 100% pure read-only pipeline tool over Rust forge-core.
 * Rust owns all DSL parsing, validation, short revision handles, and compact
 * rendering; only standalone `bashOutput(...)` reads from the host's in-memory
 * Bash output store.
 */
import type { ParameterSchemaSpec } from '@deepseek-ai/dsh-tools'
import * as dsl from './dsl.generated.ts'
import type { ForgeExec, ToolFailure } from './exec.ts'
import { Sidecar, SidecarCallError } from './sidecar.ts'
import { runQueryRequest } from './requests.ts'
import type { DshLedgerServices } from './ledger-origin.ts'
import type { BashOutputStore } from './tools-bash.ts'
export { createEditTool } from './tools-edit.ts'

const renderedByValue = new WeakMap<object, string>()

function sidecarText(rendered: string): Array<{ type: 'text'; text: string }> {
  return [{ type: 'text', text: rendered }]
}

function withRendered<T extends Record<string, unknown>>(rendered: string, value: T): T {
  renderedByValue.set(value, rendered)
  return value
}

function failure(error: string): ToolFailure {
  return { error }
}

const QUERY_OUTPUT_SCHEMA = {
  type: 'object',
  additionalProperties: true,
  properties: {
    items: { type: 'array', required: true, items: { type: 'object', additionalProperties: true } },
    count: { type: 'integer', required: true },
    complete: { type: 'boolean', required: true },
    notes: { type: 'array', required: true, items: { type: 'json' } },
    sources: { type: 'array', required: true, items: { type: 'object', additionalProperties: true } },
  },
} as const

const QUERY_PARAMETERS: ParameterSchemaSpec = {
  q: {
    type: 'string',
    required: true,
    description: [
      `Read-only pipeline. Sources accept T or T[]: ${dsl.batchSources}.`,
      `Also: ${dsl.otherSources}. Standalone: ${dsl.bashOutput}.`,
      `Transforms via |: ${dsl.transforms}. Filter with ==, !=, ~=, ^= or exists(field); aggregate by ${dsl.aggregates}.`,
    ].join(' '),
  },
}

export function createQueryTool(
  sidecar: Sidecar,
  _execProps: unknown,
  _ledgerServices?: DshLedgerServices,
  getHostService?: (name: string) => unknown,
  bashOutputs?: BashOutputStore,
) {
  return {
    name: 'forge_query',
    description: `Pure read-only workspace query pipeline: ${dsl.read}, ${dsl.outline}, ${dsl.search}, ${dsl.diffFile}, ${dsl.stat}, ${dsl.history}, or ${dsl.bashOutputShort}.`,
    argumentHelp: [
      `Pass a read-only pipeline in q. Examples: ${dsl.read}, ${dsl.outline}, ${dsl.searchBatch}.`,
      `Pipe transforms with |: ${dsl.limit}. Aggregate: ${dsl.aggregate}.`,
      `Git/ledger diff: ${dsl.diffFile} or ${dsl.diffLedger}.`,
      `Host bash slices: ${dsl.bashOutput}.`,
    ].join(' '),
    parameters: QUERY_PARAMETERS,
    output: {
      schema: QUERY_OUTPUT_SCHEMA,
      render: (_args: unknown, value: Record<string, unknown>) =>
        sidecarText(renderedByValue.get(value) ?? JSON.stringify(value)),
    },
    isConcurrencySafe: () => true,
    async execute(args: Record<string, unknown>, exec: ForgeExec | undefined) {
      try {
        const query = typeof args.q === 'string' ? args.q : ''
        if (!query.trim()) {
          throw new Error(`EPARAM: q is required. Example: ${dsl.defaultQuery}`)
        }
        const { rendered, value } = await runQueryRequest(sidecar, query, exec, getHostService, bashOutputs)
        return withRendered(rendered, value)
      } catch (error) {
        return failure(callErrorMessage(error))
      }
    },
  } as const
}

function callErrorMessage(error: unknown): string {
  if (error instanceof SidecarCallError) return error.message
  if (error instanceof Error) return error.message
  return String(error)
}
