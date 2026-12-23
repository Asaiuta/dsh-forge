import type { ParameterSchemaSpec } from '@deepseek-ai/dsh-tools'
import type { ForgeExec } from './exec.ts'

const PACKS = ['file_ops', 'governance', 'project', 'resolve', 'verify'] as const
export type ForgePack = typeof PACKS[number]
type Agent = NonNullable<ForgeExec['agent']>
/** Add one pack tool to an agent's scope; false keeps it out of the result. */
export type ActivateTool = (agent: Agent, pack: ForgePack, name: string) => boolean

export function createDiscovery(activate: ActivateTool) {
  const enabled = new WeakMap<Agent, Set<ForgePack>>()
  const names = new Map<ForgePack, string[]>()
  return {
    isEnabled(agent: Agent, pack: ForgePack): boolean {
      return enabled.get(agent)?.has(pack) === true
    },
    forget(agent: Agent): void {
      enabled.delete(agent)
    },
    declare(pack: ForgePack, name: string): void {
      names.set(pack, [...names.get(pack) ?? [], name])
    },
    tool: {
      name: 'forge_discover',
      description: 'Load until turn end.',
      parameters: {
        packs: { type: 'array', required: true, items: { type: 'string', enum: [...PACKS] },
          description: 'File operations (including empty files), history/rollback, plans, tickets, JS/Python functions or Rust test.' },
      } satisfies ParameterSchemaSpec,
      output: {
        schema: { type: 'object', additionalProperties: false, properties: {
          tools: { type: 'array', required: true, items: { type: 'string' } },
        } } as const,
        render: (_args: unknown, value: { tools: string[] }) => [{ type: 'text' as const, text: value.tools.length
          ? `Available next step: ${value.tools.join(', ')}`
          : 'No tools from these packs are available to this agent.' }],
      },
      isConcurrencySafe: () => true,
      async execute(args: Record<string, unknown>, exec: ForgeExec | undefined) {
        const agent = exec?.agent
        if (!agent) throw new Error('forge_discover requires an active DSH agent')
        if (!Array.isArray(args.packs) || !args.packs.length) throw new Error('Select at least one pack')
        exec.signal?.throwIfAborted()
        const requested = [...new Set(args.packs as ForgePack[])]
        const loaded = requested.flatMap(pack => {
          const tools = (names.get(pack) ?? []).filter(name => activate(agent, pack, name))
          return tools.length ? [{ pack, tools }] : []
        })
        const selected = enabled.get(agent) ?? new Set<ForgePack>()
        for (const { pack } of loaded) selected.add(pack)
        enabled.set(agent, selected)
        return { tools: [...new Set(loaded.flatMap(({ tools }) => tools))] }
      },
    },
  }
}
