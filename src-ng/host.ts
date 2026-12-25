/**
 * The SDK boundary for the ng shell: defineTool + argument hygiene + the
 * execution guard + compaction evidence, stamped with FORGE_DEFINITION_TAG.
 *
 * Compact rendering lives inside Rust; this adapter only binds the returned
 * text and compaction evidence to the invocation via WeakMaps (zero full
 * JSON.stringify caching).
 */
import { defineTool, ToolArgsError, type ParameterSchemaSpec, type ValueSchemaSpec, type ToolDefinition, type ToolRunContext } from '@deepseek-ai/dsh-tools'
import { workdirOf, type ForgeExec } from './exec.ts'
import { normalizeToolArgs, type ArgHygiene } from './param-hygiene.ts'
import type { ForgeFileSystem, ForgeFsEvents } from './execution.ts'
import { compactionEvidence, type EvidenceValue } from './compaction-evidence.ts'

/** Marks a definition as forge's own, so hiding logic can tell it from host built-ins. */
export const FORGE_DEFINITION_TAG = 'dshForgeName'

type Json = null | string | number | boolean | Json[] | { [key: string]: Json }
type TextBlocks = Array<{ type: 'text'; text: string }>

interface SavedMeta {
  rendered: TextBlocks
  evidence?: Record<string, EvidenceValue>
}

interface Factory<V, O extends ValueSchemaSpec> {
  name: string
  description: string
  parameters: ParameterSchemaSpec
  output: { schema: O; render(args: unknown, value: V): TextBlocks }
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

function isDirectReadResult(tool: string, value: unknown): boolean {
  if (tool !== 'forge_query' || !value || typeof value !== 'object' || Array.isArray(value)) return false
  const sources = (value as Record<string, unknown>).sources
  if (!Array.isArray(sources) || sources.length !== 1) return false
  const first = sources[0] as Record<string, unknown> | undefined
  return first?.op === 'read' && first?.directRead === true
}

export function defineForgeTool<V, O extends ValueSchemaSpec>(
  factory: Factory<V, O>,
  guard?: (exec: ForgeExec | undefined, args: Record<string, unknown>, tool: string) => Promise<ForgeExec>,
  integration?: { fs?: ForgeFileSystem; events: ForgeFsEvents },
) {
  void integration
  const compile = defineTool as unknown as (options: {
    name: string; description: string; parameters: ParameterSchemaSpec
    output: { schema: ValueSchemaSpec; render(args: unknown, value: unknown): TextBlocks }
    isConcurrencySafe(args: Record<string, unknown>): boolean
    execute(args: Record<string, unknown>, exec: ToolRunContext): Promise<Json>
  }) => ToolDefinition
  const sourceSchema = factory.output.schema as ValueSchemaSpec & { properties?: Record<string, ValueSchemaSpec> }
  const outputSchema = {
    ...sourceSchema,
    properties: { ...sourceSchema.properties, workspace: { type: 'string' as const } },
  } as ValueSchemaSpec

  const metaByValue = new WeakMap<object, SavedMeta>()
  const metaByArgs = new WeakMap<object, SavedMeta>()

  const lookupMeta = (args: unknown, value: unknown): SavedMeta | undefined => {
    if (value !== null && typeof value === 'object') {
      const hit = metaByValue.get(value)
      if (hit) return hit
    }
    if (args !== null && typeof args === 'object') return metaByArgs.get(args)
    return undefined
  }

  const definition = compile({
    name: factory.name,
    description: factory.description,
    parameters: factory.parameters,
    isConcurrencySafe: (args) => factory.isConcurrencySafe(args),
    output: {
      schema: outputSchema,
      render: (args, value) => lookupMeta(args, value)?.rendered ?? factory.output.render(args, value as unknown as V),
    },
    async execute(input, exec) {
      const args = input
      const guarded: ForgeExec = guard ? await guard(exec, args, factory.name) : exec
      const value = await factory.execute(args, guarded, exec as unknown as ForgeExec)
      if (typeof value === 'object' && value !== null && 'error' in value && typeof value.error === 'string') {
        throw new Error(value.error)
      }
      assertJson(value)
      const resultEvidence = compactionEvidence(
        factory.name,
        args,
        value,
        typeof (value as Record<string, unknown>)?.workspace === 'string'
          ? (value as Record<string, string>).workspace
          : workdirOf(guarded),
      )
      const content = factory.output.render(args, value as V)
      const result = resultEvidence
        ? { ...(value as Record<string, Json>), workspace: resultEvidence.workspace as string }
        : isDirectReadResult(factory.name, value)
          ? { ...(value as Record<string, Json>), workspace: workdirOf(guarded) }
          : value
      const saved: SavedMeta = { rendered: content, ...(resultEvidence ? { evidence: resultEvidence } : {}) }
      if (result !== null && typeof result === 'object') metaByValue.set(result, saved)
      if (input !== null && typeof input === 'object') metaByArgs.set(input, saved)
      return result
    },
  })

  definition.parameters.additionalProperties = false
  ;(definition as unknown as Record<string, unknown>)[FORGE_DEFINITION_TAG] = factory.name
  definition.output.presentationMeta = (args, value) => {
    if (typeof value !== 'object' || value === null || Array.isArray(value)) return null
    const forgeEvidence = lookupMeta(args, value)?.evidence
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
    if (args !== input && typeof input === 'object' && input !== null && !Array.isArray(input)
      && typeof args === 'object' && args !== null && !Array.isArray(args)) {
      const saved = metaByArgs.get(args)
      if (saved) metaByArgs.set(input, saved)
    }
    return value
  }

  if (definition.isConcurrencySafe) {
    const sdkIsConcurrencySafe = definition.isConcurrencySafe
    definition.isConcurrencySafe = (args) => sdkIsConcurrencySafe(normalizeArguments(args))
  }
  const sdkRender = definition.output.render
  definition.output.render = (args, value) => {
    const saved = lookupMeta(args, value)?.rendered
    if (saved) return saved
    return sdkRender(normalizeArguments(args), value)
  }
  const sdkMeta = definition.output.presentationMeta
  if (sdkMeta) {
    definition.output.presentationMeta = (args, value) => {
      const hit = lookupMeta(args, value)?.evidence
      if (hit) return { forgeEvidence: hit } as unknown as Json
      return sdkMeta(normalizeArguments(args), value)
    }
  }
  return definition
}
