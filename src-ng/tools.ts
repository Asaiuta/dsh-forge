/**
 * dsh-forge-ng tool factories: focused resident tools over the forge-core
 * sidecar (docs/ng-rewrite-spec.md §1). The Rust engine owns semantics and
 * byte budgets; each factory only declares a lean strict-safe schema, forwards
 * the call, and hands the sidecar's rendered text to the model through a
 * WeakMap — the value channel stays a structural core with no rendered copy.
 *
 * @module dsh-forge-ng/tools
 */
import type { ParameterSchemaSpec } from '@deepseek-ai/dsh-tools'
import { workdirOf, type ForgeExec, type ToolFailure } from './exec.ts'
import { Sidecar, SidecarCallError, PROJECT_READS, PROJECT_WRITES } from '../src/sidecar.ts'
import { runRequest } from './requests.ts'
import { BATCH_DIFF_EXAMPLE, BATCH_READ_EXAMPLE, DSL_EXAMPLE, parseQueryDsl } from './query-dsl.ts'
import { renderQueryRows } from './query-render.ts'
import type { DshLedgerServices } from './ledger-origin.ts'
import { EDIT_OUTPUT_SCHEMA } from './tools-edit.ts'
export { createEditTool } from './tools-edit.ts'

/** Rendered text travels beside the value via WeakMap, never inside it. */
const renderedByValue = new WeakMap<object, string>()

function sidecarText(rendered: string): Array<{ type: 'text'; text: string }> {
  return [{ type: 'text', text: rendered }]
}

/** One value object per call, tagged with its rendered form. */
function withRendered<T extends Record<string, unknown>>(rendered: string, value: T): T {
  renderedByValue.set(value, rendered)
  return value
}

function renderStored(_args: unknown, value: Record<string, unknown>): Array<{ type: 'text'; text: string }> {
  return sidecarText(renderedByValue.get(value) ?? JSON.stringify(value))
}

function failure(error: string): ToolFailure {
  return { error }
}

interface ExecProps {
  workdirOf(exec: ForgeExec | undefined): string
}

export function createResolveTool(sidecar: Sidecar, ledgerServices?: DshLedgerServices) {
  return {
    name: 'forge_resolve',
    description: 'Resolve a forge_edit ticket with zero-based indexes, a comma-separated list, or all. Ticket stays bound to its Agent, task, workspace and revision.',
    parameters: {
      ticket: { type: 'string', required: true, description: 'Ticket from forge_edit.' },
      teamTaskId: { type: 'string', description: 'Use the same Team task ID as the edit that issued this ticket when multiple tasks are active.' },
      choice: { type: 'string', required: true, description: 'Zero-based indexes or all. For multiple decisions use file.step:index;file.step:all, e.g. 0.1:2;1.0:all.' },
      receipt: { type: 'string', enum: ['summary', 'diff'], description: 'Default summary; diff appends committed hunks.' },
    } satisfies ParameterSchemaSpec,
    output: { schema: EDIT_OUTPUT_SCHEMA, render: renderStored },
    isConcurrencySafe: () => false,
    async execute(args: Record<string, unknown>, exec: ForgeExec | undefined) {
      try {
        if (typeof args.ticket !== 'string' || !args.ticket.trim()) throw new Error('ticket is required')
        if (typeof args.choice !== 'string' || !args.choice.trim()) throw new Error('choice is required')
        const { rendered, value } = await runRequest(sidecar, {
          method: 'edit', root: workdirOf(exec), ticket: args.ticket, choice: args.choice,
          ...(args.teamTaskId !== undefined ? { teamTaskId: args.teamTaskId } : {}),
          ...(args.receipt === 'diff' ? { receipt: 'diff' } : {}),
        }, exec, ledgerServices)
        return withRendered(rendered, value)
      } catch (error) {
        return failure(callErrorMessage(error))
      }
    },
  } as const
}

// ---------------------------------------------------------------------------
// forge_query — ProjectForge Pipeline DSL over the Rust v2 engine
// ---------------------------------------------------------------------------

const str = { type: 'string' } as const
const int = { type: 'integer' } as const
const bool = { type: 'boolean' } as const
const strings = { type: 'array', items: str } as const
type Args = Record<string, unknown>

const QUERY_PARAMETERS: ParameterSchemaSpec = {
  query: {
    type: 'string',
    required: true,
    description: [
      'Only read/outline/unit inherit paths. read 1-20 text ranges or symbols.',
      'search 1-16 literals OR, path="src", glob, before/after, limit, cursor, multiline, mode="plain" (lowercase ignores case), "regex", "fuzzy", outputMode="content", "count", "summary", "files_with_matches".',
      'diff(target, paths|glob, includePatch) needs exact paths for patches.',
      'files, outline(detail="full") adds fields, symbols, refs, diagnostics, graph, bridges, dependencies, dependents, impact, pathBetween, history, slice, unitCallers.',
      '| filter, project(path,line), distinct, groupBy, count(), sortBy, top, aggregate, join, limit, stageEdit (reason commits).',
    ].join(' '),
  },
  reason: { type: 'string' },
  teamTaskId: { type: 'string' },
}

export function createQueryTool(
  sidecar: Sidecar,
  _execProps: ExecProps,
  ledgerServices?: DshLedgerServices,
  getHostService?: (name: string) => unknown,
) {
  return {
    name: 'forge_query',
    description: `${BATCH_READ_EXAMPLE} or search(["TODO","FIXME"]) or ${BATCH_DIFF_EXAMPLE}.`,
    argumentHelp: [
      `Start with one source. Try ${DSL_EXAMPLE} or ${BATCH_DIFF_EXAMPLE}.`,
      'Resume read(cursor="..."). Use diff("head"), diff("staged") or diff("b1:n0"). Git patches need 1-20 exact paths.',
      'Try bridges("ipc",view="issues"), history(content="x") or outline("a.ts") | filter(kind == "function").',
      'stageEdit("a.ts",target="old",replace="new") stages a capsule unless reason is set.',
    ].join(' '),
    hygiene: { keepEmptyWhen: (args: Args) => args.reason === '' ? [] : ['reason'] },
    parameters: QUERY_PARAMETERS,
    output: {
      schema: { type: 'object', additionalProperties: false, properties: {
        items: { type: 'array', required: true, items: { type: 'object', additionalProperties: true } },
        count: { type: 'integer', required: true },
        complete: { type: 'boolean', required: true },
        notes: { type: 'array', required: true, items: { type: 'json' } },
        sources: { type: 'array', required: true, items: { type: 'object', additionalProperties: true } },
        projectId: str, total: int, snapshot: str, revision: str, symbol: str, failed: int, successComplete: bool,
        fileLines: int, eof: bool, displayTruncated: bool, pageComplete: bool,
        nextCursor: str, nextOffset: int, nextCharOffset: int, format: str, path: str, bytes: int, encoding: str, header: bool, columns: strings, sheets:strings, sheet:str,
        binaryFormat: str, arch: str, bits: int, endian: str, entryPoint: str,
        libraries: strings, exportCount: int, importCount: int, offset: int, limit: int,
        sections: { type: 'array', items: { type: 'object', additionalProperties: true } },
        mitigations: { type: 'object', additionalProperties: true },
        imports: { type: 'array', items: { type: 'object', additionalProperties: true } },
        exports: { type: 'array', items: { type: 'object', additionalProperties: true } },
      } },
      render: (_args: unknown, value: Record<string, unknown>) =>
        sidecarText(renderQueryRows(value, renderedByValue.get(value) ?? JSON.stringify(value))),
    },
    isConcurrencySafe: (args?: Record<string, unknown>) => {
      if (args?.reason !== undefined || typeof args?.query !== 'string') return false
      try { return !parseQueryDsl(args.query).some(step => step.op === 'stageEdit') }
      catch { return false }
    },
    async execute(args: Record<string, unknown>, exec: ForgeExec | undefined) {
      try {
        if (typeof args.query !== 'string' || !args.query.trim()) {
          throw new Error(`EPARAM: query is required. Example: ${DSL_EXAMPLE}`)
        }
        const steps = parseQueryDsl(args.query)
        const { rendered, value } = await runRequest(sidecar, {
          method: 'query',
          root: workdirOf(exec),
          steps,
          ...(args.reason !== undefined ? { reason: args.reason } : {}),
          ...(args.teamTaskId !== undefined ? { teamTaskId: args.teamTaskId } : {}),
        }, exec, ledgerServices, getHostService)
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

// ---------------------------------------------------------------------------
// forge_project — workspace session metadata & todos
// ---------------------------------------------------------------------------

function normalizeProjectArgs(input: Args): Args {
  const args: Args = { ...input }
  const action = String(args.action ?? '')
  if (action !== 'todo') {
    delete args.status
    if (args.revision === 0) delete args.revision
  }
  if (args.status === 'unchanged') delete args.status
  if (args.offset === 0) delete args.offset
  if (args.includePatch === false) delete args.includePatch
  return args
}

export function createProjectTool(sidecar: Sidecar) {
  return {
    name: 'forge_project',
    description: 'Current workspace. create a private plan or register a shared plan by name. list searches text. Pass projectId for shared actions. Mutations require revision. todo adds text or updates todoId. topic posts text. layer maps prefix to name. canvas checks dependencies.',
    parameters: {
      action: { type: 'string', required: true, enum: [...PROJECT_READS, ...PROJECT_WRITES] },
      name: str,
      projectId: str,
      revision: int,
      todoId: int,
      linkBatch: {type:'integer',description:'todo only. Attach a visible ledger batch.'},
      text: str,
      status: { type: 'string', enum: ['unchanged', 'open', 'in_progress', 'blocked', 'done'] },
      prefix: str,
      offset: int,
      fromBatch: int,
      toBatch: int,
      includePatch: bool,
    } satisfies ParameterSchemaSpec,
    hygiene: {
      zeroMeansAbsent: ['todoId', 'linkBatch', 'fromBatch', 'toBatch'],
      keepEmptyWhen: (args: Args) => {
        if (args.action === 'create' && args.name !== '') return ['name']
        if (args.action === 'todo' && args.text !== '') return ['text']
        if (args.action === 'select' && args.projectId !== '') return ['projectId']
        return []
      },
      normalize: normalizeProjectArgs,
    },
    output: {
      schema: { type: 'object', additionalProperties: true, properties: { projectId: str, revision: int } } as const,
      render: renderStored,
    },
    isConcurrencySafe: (args?: Record<string, unknown>) => PROJECT_READS.some(name => name===args?.action),
    async execute(args: Record<string, unknown>, exec: ForgeExec | undefined) {
      try {
        const { status, ...rest } = args
        const done = status === 'done' ? true : status === 'open' ? false : undefined
        const { rendered, value } = await runRequest(sidecar, {
          ...rest,
          ...(done !== undefined ? { done } : status ? { status } : {}),
          method: 'project',
        }, exec)
        return withRendered(rendered, value)
      } catch (error) {
        return failure(callErrorMessage(error))
      }
    },
  } as const
}
