/** Native read projection backed by exact evidence in the current provider request. */
import type { ToolDefinition, ToolExecution, ToolExecutionResult } from '@deepseek-ai/dsh-tools'
import { isSingleReadQuery, parseQueryDsl } from './query-dsl.ts'

type Data = Record<string, any>
type Agent = { session: { id?: string; surface?: { contentGeneration?: unknown } } }
type Entry = { args: string; workspace: string; body: string; callId: string; messageId?: string; published: boolean; bytes: number; epoch: number }
type State = { agent: Agent; session: Agent['session']; generation: number; epoch: number; entries: Map<unknown, Entry>; proof: Map<Entry, string> }
export interface ReadDedupHost {
  on?(event: string, listener: (...args: any[]) => any, options?: { global?: boolean }): (() => void) | void
}
const MAX_AGENTS = 16, MAX_ENTRIES = 32, MAX_BYTES = 2 * 1024 * 1024
const data = (value: unknown): Data | undefined => value !== null && typeof value === 'object' && !Array.isArray(value) ? value as Data : undefined
const encoded = (value: unknown): string => Array.isArray(value) ? `[${value.map(encoded).join(',')}]`
  : data(value) ? `{${Object.keys(value as object).sort().map(key => `${JSON.stringify(key)}:${encoded((value as Data)[key])}`).join(',')}}`
    : JSON.stringify(value) ?? 'undefined'
const textContent = (body: string) => [{ type: 'text' as const, text: body }]
function canonicalQueryArgs(value: unknown): Data | undefined {
  const raw = data(value)
  if (!raw || typeof raw.query !== 'string') return
  const out: Data = { query: raw.query }
  if (typeof raw.reason === 'string' && raw.reason.trim() !== '') out.reason = raw.reason
  if (typeof raw.teamTaskId === 'string' && raw.teamTaskId.trim() !== '') out.teamTaskId = raw.teamTaskId
  return out
}
function generation(agent: Agent): number | undefined {
  try {
    const value = agent.session?.surface?.contentGeneration
    return Number.isSafeInteger(value) && Number(value) >= 0 ? value as number : undefined
  } catch { return undefined }
}
function bodyOf(content: unknown): string | undefined {
  if (!Array.isArray(content) || content.length !== 1 || content[0]?.type !== 'text' || typeof content[0].text !== 'string') return
  const block = content[0]
  return Object.keys(block).length === 2 ? block.text : undefined
}

/** Only one model-authored call followed by its one durable result can prove visibility. */
function visible(options: Data, state: State): Map<Entry, string> {
  const proof = new Map<Entry, string>(), messages = options.messages
  if (!Array.isArray(messages)) return proof
  for (const entry of state.entries.values()) {
    if (!entry.published || !entry.messageId) continue
    const identities = messages.filter(message => message?.id === entry.messageId)
    const results = messages.filter(message => message?.role === 'tool' && message.toolCallId === entry.callId)
    if (identities.length !== 1 || results.length !== 1 || identities[0] !== results[0]) continue
    const result = results[0], position = messages.indexOf(result)
    if (result.isError || result.source?.kind !== 'tool' || result.source.callId !== entry.callId || bodyOf(result.content) !== entry.body) continue
    const calls = messages.flatMap((message, index) => message?.role === 'assistant' && Array.isArray(message.content)
      ? message.content.filter((block: Data) => block?.type === 'tool-call' && block.id === entry.callId)
        .map((call: Data) => ({ call, index, model: message.source?.kind === 'model' })) : [])
    if (calls.length !== 1 || !calls[0].model || calls[0].index >= position || calls[0].call.name !== 'forge_query') continue
    try {
      const parsed = canonicalQueryArgs(JSON.parse(calls[0].call.arguments))
      if (parsed && encoded(parsed) === entry.args) proof.set(entry, entry.messageId)
    } catch { /* Unparseable provider arguments do not establish identity. */ }
  }
  return proof
}

const COORDINATES = ['workspace', 'path', 'revision', 'snapshot', 'format', 'bytes', 'total', 'complete', 'successComplete', 'failed',
  'fileLines', 'eof', 'displayTruncated', 'pageComplete',
  'nextCursor', 'nextOffset', 'nextCharOffset', 'index', 'startLine', 'endLine', 'capped', 'symbol', 'offset', 'end', 'view',
  'sheet', 'row', 'lineStart', 'lineEnd', 'block', 'type', 'table', 'cell', 'page', 'charOffset', 'charEnd', 'recordComplete', 'recordEncoding']
function coordinates(value: Data): Data {
  return Object.fromEntries(COORDINATES.filter(key => ['string', 'number', 'boolean'].includes(typeof value[key])).map(key => [key, value[key]]))
}
function compact(value: Data, entry: Entry, messageId: string): string {
  const receipt = coordinates(value)
  if (Array.isArray(value.items)) receipt.items = value.items.map(item => coordinates(data(item) ?? {}))
  return `[Unchanged read; full body is present in this model request: call=${JSON.stringify(entry.callId)} message=${JSON.stringify(messageId)}. Fresh I/O completed.]\n${JSON.stringify(receipt)}`
}
function harmless(exec: Readonly<ToolExecution>): boolean {
  if (exec.name === 'forge_query') {
    const query = canonicalQueryArgs(exec.arguments)
    if (!query || query.reason !== undefined) return false
    try {
      return !parseQueryDsl(query.query).some(step => step.op === 'stageEdit')
    } catch { return false }
  }
  if (['forge_history', 'ops_inspect_local_file', 'ops_read_files',
    'ops_read_pdf', 'ops_read_docx', 'ops_read_table', 'ops_glob', 'ops_grep', 'ops_stat', 'ops_diff', 'ops_status', 'ops_discover_tools'].includes(exec.name)) return true
  const args = data(exec.arguments)
  return exec.name === 'forge_file' && args?.action === 'stat'
    || exec.name === 'forge_edit' && args?.dryRun === true
    || exec.name === 'forge_rollback' && args?.rollbackMode === 'preview'
}

/** Wrap the final content hook only: execution, permissions, I/O and value remain intact. */
export function createReadDedup(host: ReadDedupHost) {
  const states = new Map<Agent, State>(), disposers: Array<() => void> = []
  let stopped = false
  const invalidate = (state: State) => { state.epoch++; state.proof.clear() }
  const current = (agent: Agent): State | undefined => {
    if (stopped || !host.on) return
    const version = generation(agent), previous = states.get(agent)
    if (version === undefined) { states.delete(agent); return }
    if (previous?.session === agent.session && previous.generation === version) return previous
    states.delete(agent)
    if (states.size >= MAX_AGENTS) states.delete(states.keys().next().value!)
    const state: State = { agent, session: agent.session, generation: version, epoch: 0, entries: new Map(), proof: new Map() }
    states.set(agent, state)
    return state
  }
  const trim = (state: State) => {
    let bytes = [...state.entries.values()].reduce((sum, entry) => sum + entry.bytes, 0)
    while (state.entries.size > MAX_ENTRIES || bytes > MAX_BYTES) {
      const token = state.entries.keys().next().value!, entry = state.entries.get(token)!
      state.entries.delete(token); state.proof.delete(entry); bytes -= entry.bytes
    }
  }
  const dispatch = (_kind: unknown, event: string, args: any[]) => {
    if (stopped || !Array.isArray(args)) return
    if (event === 'tools/result') {
      const [exec, result] = args as [Readonly<ToolExecution>, ToolExecutionResult]
      const agent = exec?.agent as unknown as Agent | undefined, state = agent && current(agent)
      if (!state) return
      if (!harmless(exec)) { invalidate(state); return }
      const entry = state.entries.get(exec.token)
      if (!entry) return
      if (exec.parent || exec.signal?.aborted || result.isError || entry.epoch !== state.epoch || bodyOf(result.content) !== entry.body) {
        state.entries.delete(exec.token); state.proof.delete(entry); return
      }
      if ([...state.entries.values()].some(other => other !== entry && other.callId === entry.callId)) { states.delete(agent!); return }
      entry.published = true
    } else if (event === 'session/event') {
      const [session, change] = args
      for (const state of [...states.values()]) {
        if (state.session !== session) continue
        if (change?.type === 'sandbox/mode' || String(change?.type).includes('compact')) { states.delete(state.agent); continue }
        if (current(state.agent) !== state || change?.type !== 'tool/result') continue
        const message = change.data?.message
        for (const entry of state.entries.values()) {
          if (!entry.published || entry.callId !== message?.toolCallId) continue
          if (message.isError || message.source?.kind !== 'tool' || message.source.callId !== entry.callId
            || typeof message.id !== 'string' || !message.id || message.id.length > 256
            || bodyOf(message.content) !== entry.body || entry.messageId && entry.messageId !== message.id) {
            states.delete(state.agent); break
          }
          entry.messageId = message.id
        }
      }
    } else if (event === 'agent/disposed') states.delete(args[0]?.agent)
    else if (event === 'session/disposed') {
      for (const state of states.values()) if (state.session === args[0]) states.delete(state.agent)
    }
  }
  const stream = async function* (options: Data, next: () => AsyncIterable<any>) {
    const candidates = [...states.values()].filter(state => state.session.id === options.sessionId)
    for (const state of candidates) invalidate(state)
    // No owner identity or multiple owners is insufficient evidence, even with matching text.
    if (!options.sessionId || options.purpose || candidates.length !== 1) {
      if (!options.sessionId) for (const state of states.values()) invalidate(state)
      yield* next(); return
    }
    const state = candidates[0], epoch = state.epoch
    if (current(state.agent) !== state) { yield* next(); return }
    const before = visible(options, state)
    let finished = false
    for await (const chunk of next()) {
      if (chunk?.type === 'finish') finished = chunk.reason?.kind === 'stop' || chunk.reason?.kind === 'tool-calls'
      yield chunk
    }
    if (!finished || options.signal?.aborted || current(state.agent) !== state || state.epoch !== epoch) return
    const after = visible(options, state)
    state.proof = new Map([...before].filter(([entry, id]) => after.get(entry) === id))
  }
  if (host.on) {
    for (const off of [host.on('internal/dispatch', dispatch, { global: true }), host.on('llm/stream', stream)]) {
      if (typeof off === 'function') disposers.push(off)
    }
  }
  return {
    wrap<T extends ToolDefinition>(tool: T): T {
      if (tool.name !== 'forge_query' || !host.on) return tool
      return { ...tool, finalizeContent(exec, result) {
        const inherited = tool.finalizeContent?.(exec, result)
        try {
          if (stopped || exec.parent || exec.signal?.aborted || result.isError || !exec.agent || !exec.token
            || typeof exec.callId !== 'string' || !exec.callId || exec.callId.length > 256) return inherited
          const query = canonicalQueryArgs(exec.arguments)
          if (!query || query.reason !== undefined || !isSingleReadQuery(query)) return inherited
          const value = data(result.value), body = bodyOf(result.content)
          if (!value || !body || value.error || Number(value.failed ?? 0) !== 0
            || typeof value.workspace !== 'string' || !value.workspace || !Array.isArray(value.items)
            || value.items.some(item => !data(item) || item.error)
            || !/^[a-f0-9]{64}$/i.test(String(value.revision ?? value.snapshot ?? ''))) return inherited
          if (bodyOf(tool.output.render(exec.arguments, result.value)) !== body
            || inherited !== undefined && bodyOf(inherited) !== body) return inherited
          const state = current(exec.agent as unknown as Agent)
          if (!state) return inherited
          const args = encoded(query)
          for (const [entry, messageId] of state.proof) {
            if (entry.args !== args || entry.workspace !== value.workspace || entry.body !== body) continue
            const short = compact(value, entry, messageId)
            if (Buffer.byteLength(short) < Buffer.byteLength(body)) return textContent(short)
          }
          const bytes = Buffer.byteLength(body) + Buffer.byteLength(args) + Buffer.byteLength(value.workspace) + 512
          if (bytes <= MAX_BYTES) {
            state.entries.set(exec.token, { args, workspace: value.workspace, body, callId: exec.callId, published: false, bytes, epoch: state.epoch })
            trim(state)
          }
        } catch { /* Missing or malformed host evidence preserves the full result. */ }
        return inherited
      } } as T
    },
    dispose() {
      stopped = true; states.clear()
      for (const off of disposers.splice(0)) { try { off() } catch { /* Continue scope teardown. */ } }
    },
  }
}
