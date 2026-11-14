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
  isConcurrencySafe(): boolean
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
export function defineForgeTool<V, O extends ValueSchemaSpec>(factory: Factory<V, O>, guard?: (exec: ForgeExec | undefined, args: Record<string, unknown>, tool: string) => Promise<ForgeExec>,
  integration?: { fs?: ForgeFileSystem; events: ForgeFsEvents }) {
  void integration
  const compile = defineTool as unknown as (options: {
    name: string; description: string; parameters: ParameterSchemaSpec
    output: { schema: ValueSchemaSpec; render(args: unknown, value: unknown): Array<{ type: 'text'; text: string }> }
    isConcurrencySafe(): boolean
    execute(args: Record<string, unknown>, exec: ToolRunContext): Promise<Json>
  }) => ToolDefinition
  const sourceSchema = factory.output.schema as ValueSchemaSpec & { properties?: Record<string, ValueSchemaSpec> }
  const outputSchema = { ...sourceSchema, properties: { ...sourceSchema.properties,
    workspace: { type: 'string' as const },
  } } as ValueSchemaSpec
  const evidence = new WeakMap<object, Map<string, Record<string, EvidenceValue>>>()
  const definition = compile({
    name: factory.name,
    description: factory.description,
    parameters: factory.parameters,
    isConcurrencySafe: () => factory.isConcurrencySafe(),
    output: { schema: outputSchema, render: (args, value) => factory.output.render(args, value as unknown as V) },
    async execute(input, exec) {
      const args = cleanArgs(input, factory.hygiene)
      const guarded: ForgeExec = guard ? await guard(exec, args, factory.name) : exec
      const value = await factory.execute(args, guarded, exec as unknown as ForgeExec)
      if (typeof value === 'object' && value !== null && 'error' in value && typeof value.error === 'string') {
        throw new Error(value.error)
      }
      assertJson(value)
      const resultEvidence = compactionEvidence(factory.name, args, value,
        typeof (value as Record<string, unknown>)?.workspace === 'string' ? (value as Record<string, string>).workspace
          : workdirOf(guarded))
      if (resultEvidence) {
        const result = { ...(value as Record<string, Json>), workspace: resultEvidence.workspace as string }
        const entries = evidence.get(input) ?? new Map<string, Record<string, EvidenceValue>>()
        entries.set(JSON.stringify(result), resultEvidence)
        evidence.set(input, entries)
        return result
      }
      return value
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
