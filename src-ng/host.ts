/**
 * The SDK boundary for the ng shell: defineTool + argument hygiene + the
 * execution guard + compaction evidence, stamped with FORGE_DEFINITION_TAG.
 *
 * Ported from the old src/host.ts. The ledger-frozen presentation layer
 * (freezePresentation / client diff cards) is deliberately dropped: the ng
 * ledger lives in the sidecar and the client reads it through ledger-api, so
 * the card contract has nothing to freeze here. presentationMeta keeps only
 * the compaction evidence (meta.forgeEvidence, consumed by Blackhole local
 * compaction routing).
 *
 * @module dsh-forge-ng/host
 */
import { defineTool, type ParameterSchemaSpec, type ValueSchemaSpec, type ToolDefinition, type ToolRunContext } from '@deepseek-ai/dsh-tools'
import { workdirOf, type ForgeExec } from './exec.ts'
import { cleanArgs, type ArgHygiene } from './param-hygiene.ts'
import type { ForgeFileSystem, ForgeFsEvents } from './execution.ts'
import { compactionEvidence, type EvidenceValue } from './compaction-evidence.ts'

/** Marks a definition as forge's own, so hiding logic can tell it from host built-ins. */
export const FORGE_DEFINITION_TAG = 'dshForgeName'

type Json = null | string | number | boolean | Json[] | { [key: string]: Json }
interface Factory<V, O extends ValueSchemaSpec> {
  name: string
  description: string
  parameters: ParameterSchemaSpec
  output: { schema: O; render(args: unknown, value: V): Array<{ type: 'text'; text: string }> }
  isConcurrencySafe(args?: Record<string, unknown>): boolean
  hygiene?: ArgHygiene
  execute(args: Record<string, unknown>, exec: ForgeExec | undefined, raw?: ForgeExec): Promise<unknown>
}
function assertJson(value: unknown): asserts value is Json {
  if (value === null || typeof value === 'string' || typeof value === 'boolean') return
  if (typeof value === 'number' && Number.isFinite(value)) return
  if (Array.isArray(value)) { value.forEach(assertJson); return }
  if (typeof value === 'object') { Object.values(value).forEach(assertJson); return }
  throw new TypeError('forge returned a non-JSON value')
}
/** The empty form a strict upstream leaves behind: no value, therefore no intent. */
function isEmptyForm(value: unknown): boolean {
  return value === 0 || typeof value === 'string' && value.trim() === ''
}
/**
 * Step-level twin of `cleanArgs`.
 *
 * A strict function-schema upstream marks every declared step property as
 * required, so a `find` step arrives as `{find, replaceWith, start:0, end:0,
 * after:0, text:'', expect:''}`. The line engine reads presence rather than
 * value, so that filler makes every target step contradict itself ("target
 * cannot use start, end, after, text") and the whole batch is refused.
 *
 * Only the empty/zero form is dropped, and only next to `find`: `after:0` alone
 * is a real insert at the file start, and a non-default coordinate next to
 * `find` is still the caller contradicting itself — that trade stays refused.
 * `replaceWith:''` is never touched: an empty replacement deletes the match.
 *
 * The filler can also be the `find` itself. When the caller used a numbered
 * range, the same upstream fills `find` and `replaceWith` with `''`; an empty
 * string names no text to locate, so it is filler too and must go, otherwise
 * the engine reads a `target` step and rejects the range that carries the
 * intent. A non-empty `find` keeps its `replaceWith:''` — that deletes a match.
 */
function cleanSteps(steps: unknown): unknown {
  if (!Array.isArray(steps)) return steps
  return steps.map((step) => {
    if (!step || typeof step !== 'object' || Array.isArray(step)) return step
    const next = { ...(step as Record<string, unknown>) }
    if (typeof next.find !== 'string') return next
    for (const key of ['start', 'end', 'after', 'text', 'expect']) {
      if (isEmptyForm(next[key])) delete next[key]
    }
    if (next.find.trim() === '') {
      delete next.find
      if (next.replaceWith === '') delete next.replaceWith
    }
    return next
  })
}
export function defineForgeTool<V, O extends ValueSchemaSpec>(factory: Factory<V, O>, guard?: (exec: ForgeExec | undefined, args: Record<string, unknown>, tool: string) => Promise<ForgeExec>,
  integration?: { fs?: ForgeFileSystem; events: ForgeFsEvents }) {
  void integration
  const compile = defineTool as unknown as (options: {
    name: string; description: string; parameters: ParameterSchemaSpec
    output: { schema: ValueSchemaSpec; render(args: unknown, value: unknown): Array<{ type: 'text'; text: string }> }
    isConcurrencySafe(args: Record<string, unknown>): boolean
    execute(args: Record<string, unknown>, exec: ToolRunContext): Promise<Json>
  }) => ToolDefinition
  const sourceSchema = factory.output.schema as ValueSchemaSpec & { properties?: Record<string, ValueSchemaSpec> }
  const outputSchema = { ...sourceSchema, properties: { ...sourceSchema.properties,
    workspace: { type: 'string' as const },
  } } as ValueSchemaSpec
  const evidence = new WeakMap<object, Map<string, Record<string, EvidenceValue>>>()
  // The SDK snapshots values before rendering. Bind the original projection to
  // the invocation arguments and structural result, never to the value identity.
  const projections = new WeakMap<object, Map<string, Array<{ type: 'text'; text: string }>>>()
  const definition = compile({
    name: factory.name,
    description: factory.description,
    parameters: factory.parameters,
    isConcurrencySafe: (args) => factory.isConcurrencySafe(args),
    output: { schema: outputSchema, render: (args, value) => {
      const saved = args !== null && typeof args === 'object' ? projections.get(args)?.get(JSON.stringify(value)) : undefined
      return saved ?? factory.output.render(args, value as unknown as V)
    } },
    async execute(input, exec) {
      const args = cleanArgs(input, factory.hygiene)
      args.steps = cleanSteps(args.steps)
      if (Array.isArray(args.files)) args.files = args.files.map(file => {
        if (!file || typeof file !== 'object' || Array.isArray(file)) return file
        const selection = { ...file }
        for (const key of ['symbol', 'revision']) {
          if (typeof selection[key] === 'string' && selection[key].trim() === '') delete selection[key]
        }
        selection.steps = cleanSteps(selection.steps)
        return selection
      })
      const guarded: ForgeExec = guard ? await guard(exec, args, factory.name) : exec
      const value = await factory.execute(args, guarded, exec as unknown as ForgeExec)
      if (typeof value === 'object' && value !== null && 'error' in value && typeof value.error === 'string') {
        throw new Error(value.error)
      }
      assertJson(value)
      const resultEvidence = compactionEvidence(factory.name, args, value,
        typeof (value as Record<string, unknown>)?.workspace === 'string' ? (value as Record<string, string>).workspace
          : workdirOf(guarded))
      const content = factory.output.render(args, value as V)
      const result = resultEvidence ? { ...(value as Record<string, Json>), workspace: resultEvidence.workspace as string }
        : factory.name === 'forge_read' ? { ...(value as Record<string, Json>), workspace: workdirOf(guarded) } : value
      const key = JSON.stringify(result)
      const rendered = projections.get(input) ?? new Map<string, Array<{ type: 'text'; text: string }>>()
      rendered.set(key, content)
      projections.set(input, rendered)
      if (resultEvidence) {
        const entries = evidence.get(input) ?? new Map<string, Record<string, EvidenceValue>>()
        entries.set(key, resultEvidence)
        evidence.set(input, entries)
      }
      return result
    },
  })
  ;(definition as unknown as Record<string, unknown>)[FORGE_DEFINITION_TAG] = factory.name
  definition.output.presentationMeta = (args, value) => {
    if (typeof args !== 'object' || args === null || typeof value !== 'object' || value === null || Array.isArray(value)) return null
    const forgeEvidence = evidence.get(args)?.get(JSON.stringify(value))
    return forgeEvidence ? { forgeEvidence } as unknown as Json : null
  }
  return definition
}
