import path from 'node:path'
import { canonicalWorkspace } from './fs-paths.ts'

interface DshAgent {
  id?: string
  ctx?: { get(name: string): unknown }
  session?: { header?: { id?: string; cwd?: string; origin?: string } }
}

interface Subagents {
  rootOf(agent: DshAgent): DshAgent
  namesOf(agent: DshAgent): { self?: string; parent?: string }
}

export interface DshAgentIdentity {
  agent: DshAgent
  sessionId: string
  agentId: string
  rootSessionId: string
  rootAgentId: string
  agentName: string
  parentAgentName?: string
}

export function dshAgentService<T>(agent: unknown, name: string): T | undefined {
  if (!agent || typeof agent !== 'object') return undefined
  try { return (agent as DshAgent).ctx?.get(name) as T | undefined }
  catch { return undefined }
}

/** Resolve stable session lineage and display names from the executing DSH Agent. */
export function dshAgentIdentity(value: unknown): DshAgentIdentity | undefined {
  if (!value || typeof value !== 'object') return undefined
  const agent = value as DshAgent
  const sessionId = agent.session?.header?.id
  const agentId = agent.id
  if (!sessionId || !agentId) return undefined

  const subagents = dshAgentService<Subagents>(agent, 'subagents')
  if (!subagents && agent.session?.header?.origin === 'subagent') {
    throw new Error('DSH subagent tree is unavailable for this session')
  }
  const root = subagents?.rootOf(agent) ?? agent
  const rootSessionId = root.session?.header?.id ?? root.id
  const rootAgentId = root.id ?? rootSessionId
  if (!rootSessionId || !rootAgentId) throw new Error('DSH root session identity is unavailable')

  const names = subagents?.namesOf(agent)
  const rootNames = root === agent ? names : subagents?.namesOf(root)
  const agentName = names?.self?.trim() || (root === agent ? `父代理 (${agentId})` : `子代理 (${agentId})`)
  const parentAgentName = root === agent
    ? undefined
    : names?.parent?.trim() || rootNames?.self?.trim() || `父代理 (${rootAgentId})`

  return { agent, sessionId, agentId, rootSessionId, rootAgentId, agentName,
    ...(parentAgentName ? { parentAgentName } : {}) }
}

export interface DshSessionScope extends DshAgentIdentity {
  workspace: string
}

/** Map the session id sent by the sidebar to a live DSH Agent and its tree root. */
export function dshSessionScope(sessionId: unknown, agents: readonly unknown[]): DshSessionScope {
  if (typeof sessionId !== 'string' || !sessionId.trim()) throw new Error('sessionId is required')
  const requested = sessionId.trim()
  const agent = agents.find((item) => {
    if (!item || typeof item !== 'object') return false
    return (item as DshAgent).session?.header?.id === requested
  }) as DshAgent | undefined
  if (!agent) throw new Error('session is not active')
  const identity = dshAgentIdentity(agent)
  if (!identity) throw new Error('session identity is unavailable')
  const cwd = agent.session?.header?.cwd
  if (!cwd || !path.isAbsolute(cwd)) throw new Error('session workspace is unavailable')
  return { ...identity, workspace: canonicalWorkspace(cwd) }
}
