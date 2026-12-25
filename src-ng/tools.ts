/**
 * forge_query({ q }): 100% pure read-only pipeline tool over Rust forge-core.
 * Rust owns all DSL parsing, validation, short revision handles, and compact
 * rendering; only standalone `bashOutput(...)` reads from the host's in-memory
 * Bash output store.
 */
import type { ParameterSchemaSpec } from '@deepseek-ai/dsh-tools'
import type { ForgeExec, ToolFailure } from './exec.ts'
import { Sidecar, SidecarCallError } from '../src/sidecar.ts'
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
      'Read-only pipeline. Sources accept T or T[]: read, search, files, outline(detail="full"), unit, diagnostics, stat, graph.',
      'Also: symbols, refs, bridges, unitCallers, slice, diff("worktree"|"staged"|"head"|"bN", paths, includePatch), history, dependencies, dependents, impact, pathBetween. Standalone: bashOutput("b1", stream="stderr", offset=0, limit=8192).',
      'Transforms via |: filter(field ==|!=|~=|~=|"..." | exists(f)), project(f1,f2), distinct, groupBy, count(), sortBy, top, aggregate, join, limit.',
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
    description: 'Pure read-only workspace query pipeline: read(["a.ts:1-30","b.ts#render"]), outline(["a.ts","b.ts"]), search("TODO", path="src"), diff("worktree", paths=["a.ts"], includePatch=true), stat("a.ts"), history(limit=10), or bashOutput("b1").',
    argumentHelp: [
      'Pass a read-only pipeline in q. Examples: read(["a.ts:1-30","b.ts#render"]), outline(["a.ts","b.ts"], detail="full"), search(["TODO","FIXME"], path="src").',
      'Pipe transforms with |: files("src/*.ts") | outline() | filter(kind == "function") | limit(20).',
      'Git/ledger diff: diff("worktree", paths=["a.ts"], includePatch=true) or diff("b1", view="both").',
      'Host bash slices: bashOutput("b1", stream="stderr", offset=0, limit=8192).',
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
        const dsl = typeof args.q === 'string' ? args.q : ''
        if (!dsl.trim()) {
          throw new Error('EPARAM: q is required. Example: read(["a.ts:1-30","b.ts#render"]) or search("TODO", path="src")')
        }
        const { rendered, value } = await runQueryRequest(sidecar, dsl, exec, getHostService, bashOutputs)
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
