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
import { defineTool, ToolArgsError, type ParameterSchemaSpec, type ValueSchemaSpec, type ToolDefinition, type ToolRunContext } from '@deepseek-ai/dsh-tools'
import { workdirOf, type ForgeExec } from './exec.ts'
import { normalizeToolArgs, type ArgHygiene } from './param-hygiene.ts'
import { isSingleReadQuery } from './query-dsl.ts'
import { modelContent } from './model-content.ts'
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
  argumentHelp?: string
  execute(args: Record<string, unknown>, exec: ForgeExec | undefined, raw?: ForgeExec): Promise<unknown>
}
function assertJson(value: unknown): asserts value is Json {
  if (value === null || typeof value === 'string' || typeof value === 'boolean') return
  if (typeof value === 'number' && Number.isFinite(value)) return
  if (Array.isArray(value)) { value.forEach(assertJson); return }
  if (typeof value === 'object') { Object.values(value).forEach(assertJson); return }
  throw new TypeError('forge returned a non-JSON value')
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
      const args = input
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
      if (content.length === 1 && content[0]?.type === 'text' && value && typeof value === 'object') {
        content[0] = { type: 'text', text: modelContent(factory.name, args, value as Record<string, unknown>, guarded, content[0].text) }
      }
      const result = resultEvidence ? { ...(value as Record<string, Json>), workspace: resultEvidence.workspace as string }
        : factory.name === 'forge_query' && isSingleReadQuery(args) ? { ...(value as Record<string, Json>), workspace: workdirOf(guarded) } : value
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
  definition.parameters.additionalProperties = false
  ;(definition as unknown as Record<string, unknown>)[FORGE_DEFINITION_TAG] = factory.name
  definition.output.presentationMeta = (args, value) => {
    if (typeof args !== 'object' || args === null || typeof value !== 'object' || value === null || Array.isArray(value)) return null
    const forgeEvidence = evidence.get(args)?.get(JSON.stringify(value))
    return forgeEvidence ? { forgeEvidence } as unknown as Json : null
  }

  const normalizeArguments = (input: unknown) => normalizeToolArgs(input, definition.parameters, factory.hygiene)
  const sdkExecute = definition.execute
  definition.execute = async (input, exec) => {
    const args = normalizeArguments(input)
    let value
    try {
      value = await sdkExecute(args, exec)
    } catch (error) {
      if (error instanceof ToolArgsError && factory.argumentHelp) {
        throw new ToolArgsError([...error.violations, factory.argumentHelp])
      }
      throw error
    }
    if (args !== input && typeof input === 'object' && input !== null && !Array.isArray(input) &&
      typeof args === 'object' && args !== null && !Array.isArray(args)) {
      const savedProjections = projections.get(args)
      const savedEvidence = evidence.get(args)
      if (savedProjections) projections.set(input, savedProjections)
      if (savedEvidence) evidence.set(input, savedEvidence)
    }
    return value
  }

  if (definition.isConcurrencySafe) {
    const sdkIsConcurrencySafe = definition.isConcurrencySafe
    definition.isConcurrencySafe = (args) => sdkIsConcurrencySafe(normalizeArguments(args))
  }
  const sdkRender = definition.output.render
  definition.output.render = (args, value) => {
    const saved = typeof args === 'object' && args !== null && !Array.isArray(args)
      ? projections.get(args)?.get(JSON.stringify(value)) : undefined
    if (saved) return saved
    return sdkRender(normalizeArguments(args), value)
  }

  return definition
}
