/** The SDK boundary: failures use its exception channel, successful values are lossless JSON. */
import { defineTool, type ParameterSchemaSpec, type ValueSchemaSpec, type ToolDefinition, type ToolRunContext } from '@deepseek-ai/dsh-tools'
import { workdirOf, type ForgeExec } from './core.ts'
import { cleanArgs, type ArgHygiene } from './param-hygiene.ts'
import { freezePresentation, type ForgePresentation } from './presentation.ts'
import type { ForgeFileSystem, ForgeFsEvents } from './execution.ts'
import { compactionEvidence, type EvidenceValue } from './compaction-evidence.ts'

/**
 * Marks a definition as forge's own. `defineForgeTool` stamps it, so code that
 * meets a definition by name (the augmentation in `./augment.ts`, the guidance
 * gate) can tell forge's tools from the host's built-ins with a property read.
 */
export const FORGE_DEFINITION_TAG = 'dshForgeName'

type Json = null | string | number | boolean | Json[] | { [key: string]: Json }
interface Factory<V, O extends ValueSchemaSpec> {
  name: string
  description: string
  parameters: ParameterSchemaSpec
  output: { schema: O; render(args: unknown, value: V): Array<{ type: 'text'; text: string }> }
  isConcurrencySafe(): boolean
  /** 参数卫生声明；省略即只吃通用规则（见 param-hygiene.ts）。 */
  hygiene?: ArgHygiene
  /**
   * @param args - validated arguments.
   * @param exec - the guarded context (sandbox authorisation attached).
   * @param raw - the unmodified tool-run context of this call. Only a tool that
   *   hands work to a host seam needs it (ffcheck files its approval against the
   *   registry `callId`): `dsh-tools` keys per-execution bookkeeping by object
   *   identity, so the original must be passed on, not the guarded copy.
   */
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
  // The SDK's recursive inference over a runtime schema exceeds TS's depth.
  // Erase only inference here; keep SDK schema/argument/result validation intact.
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
  // Both supported SDK pipelines clone the value but pass the same dispatch
  // arguments to execute/render/presentationMeta. Weak keys follow dispatch
  // lifetime, including parent calls whose SDK skips presentationMeta. No UI
  // source bytes or correlation tokens enter the canonical tool value/schema.
  const presentations = new WeakMap<object, Map<string, ForgePresentation>>()
  const evidence = new WeakMap<object, Map<string, Record<string, EvidenceValue>>>()
  const coordinate = (value: Record<string, unknown>) => JSON.stringify([value.workspace ?? null, value.newBatch ?? value.batch])
  const definition = compile({
    name: factory.name,
    description: factory.description,
    parameters: factory.parameters,
    isConcurrencySafe: () => factory.isConcurrencySafe(),
    output: { schema: outputSchema, render: (args, value) => factory.output.render(args, value as unknown as V) },
    async execute(input, exec) {
      // 补全产物在进入业务前归一回「未提供」；render 仍拿原始参数，`args.view`
      // 这类渲染依据不能因为归一变空而消失。
      const args = cleanArgs(input, factory.hygiene)
      const guarded: ForgeExec = guard ? await guard(exec, args, factory.name) : exec
      const value = await factory.execute(args, guarded, exec as unknown as ForgeExec)
      if (typeof value === 'object' && value !== null && 'error' in value && typeof value.error === 'string') {
        throw new Error(value.error)
      }
      assertJson(value)
      const resultEvidence = compactionEvidence(factory.name, args, value,
        typeof (value as Record<string, unknown>)?.workspace === 'string' ? (value as Record<string, string>).workspace
          : factory.name === 'ff_project' && typeof args.workspace === 'string' ? args.workspace : workdirOf(guarded))
      let presentation
      try { presentation = await freezePresentation(factory.name, args, value as Record<string, unknown>, guarded ?? {}, integration?.fs, integration?.events) }
      catch { /* committed operations must remain visible as success */ }
      if (presentation || resultEvidence) {
        const result = { ...(value as Record<string, Json>), workspace: (value as Record<string, Json>).workspace ?? workdirOf(guarded) }
        if (resultEvidence) {
          result.workspace = resultEvidence.workspace as string
          const entries = evidence.get(input) ?? new Map<string, Record<string, EvidenceValue>>()
          entries.set(JSON.stringify(result), resultEvidence)
          evidence.set(input, entries)
        }
        if (presentation) {
          const entries = presentations.get(input) ?? new Map<string, ForgePresentation>()
          entries.set(coordinate(result), presentation)
          presentations.set(input, entries)
        }
        return result
      }
      return value
    },
  })
  // Stamped so code that meets a definition by name can tell forge's own apart
  // from a host built-in (see FORGE_DEFINITION_TAG).
  ;(definition as unknown as Record<string, unknown>)[FORGE_DEFINITION_TAG] = factory.name
  definition.output.presentationMeta = (args, value) => {
    if (typeof args !== 'object' || args === null || typeof value !== 'object' || value === null || Array.isArray(value)) return null
    const presentation = presentations.get(args)?.get(coordinate(value))
    const forgeEvidence = evidence.get(args)?.get(JSON.stringify(value))
    return presentation || forgeEvidence ? { ...presentation, ...(forgeEvidence ? { forgeEvidence } : {}) } as unknown as Json : null
  }
  definition.presentResult = (_args, result) => {
    const meta = result.meta
    if (result.isError || !meta || typeof meta !== 'object' || Array.isArray(meta) || !Array.isArray(meta.diffs) || meta.diffs.length === 0) return
    return { card: 'diff', title: `Forge batch #${meta.batch}${meta.omitted ? ` (${meta.omitted} files omitted; use ff_history)` : ''}`,
      diffs: meta.diffs as unknown as Array<{ path: string; oldText: string | null; newText: string }> }
  }
  return definition
}
