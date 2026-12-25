/** Native read projection backed by exact evidence in the current provider request. */
import type { ToolDefinition, ToolExecution, ToolExecutionResult } from '@deepseek-ai/dsh-tools'

type Data = Record<string, any>
type Agent = { session: { id?: string; header?: { id?: string; cwd?: string }; surface?: { contentGeneration?: unknown } } }
interface StoredItem {
  path: string
  revision: string
  revHandle?: string
  startLine?: number
  endLine?: number
  complete?: boolean
  displayTruncated?: boolean
  offset?: number
  end?: number
  total?: number
  view?: string
  format?: string
  text: string
}
type Entry = {
  args: string
  workspace: string
  body: string
  callId: string
  messageId?: string
  published: boolean
  bytes: number
  epoch: number
  items: StoredItem[]
}
type State = { agent: Agent; session: Agent['session']; generation: number; epoch: number; entries: Map<unknown, Entry>; proof: Map<Entry, string> }
export interface ReadDedupHost {
  on?(event: string, listener: (...args: any[]) => any, options?: { global?: boolean }): (() => void) | void
}

const MAX_AGENTS = 16, MAX_ENTRIES = 32, MAX_BYTES = 2 * 1024 * 1024
const HARMLESS_TOOLS = new Set<string>([
  'forge_query',
  'todo_write', 'list_agents', 'wait_agent', 'send_message', 'get_goal',
  'ops_inspect_local_file', 'ops_read_files',
  'ops_read_pdf', 'ops_read_docx', 'ops_read_table', 'ops_glob', 'ops_grep',
  'ops_stat', 'ops_diff', 'ops_status', 'ops_discover_tools',
])
const data = (value: unknown): Data | undefined => value !== null && typeof value === 'object' && !Array.isArray(value) ? value as Data : undefined
const encoded = (value: unknown): string => Array.isArray(value) ? `[${value.map(encoded).join(',')}]`
  : data(value) ? `{${Object.keys(value as object).sort().map(key => `${JSON.stringify(key)}:${encoded((value as Data)[key])}`).join(',')}}`
    : JSON.stringify(value) ?? 'undefined'
const textContent = (body: string) => [{ type: 'text' as const, text: body }]
const sessionIdOf = (session: Agent['session'] | undefined): string | undefined => session?.id ?? session?.header?.id

function canonicalQueryArgs(value: unknown): Data | undefined {
  const raw = data(value)
  if (!raw || typeof raw.q !== 'string') return
  return { q: raw.q }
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

function isDirectReadValue(value: Data): boolean {
  const sources = value.sources
  if (!Array.isArray(sources) || sources.length !== 1) return false
  const first = data(sources[0])
  return first?.op === 'read' && first?.directRead === true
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

function shortRev(item: Data, value: Data, coveredBy?: StoredItem): string {
  if (typeof item.revHandle === 'string' && item.revHandle) return item.revHandle
  if (typeof coveredBy?.revHandle === 'string' && coveredBy.revHandle) return coveredBy.revHandle
  const digest = typeof item.revision === 'string' ? item.revision : String(value.revision ?? value.snapshot ?? '')
  return /^[a-f0-9]{64}$/i.test(digest) ? digest.slice(0, 12) : digest
}

function itemSummary(item: Data, value: Data, coveredBy?: StoredItem): string {
  const file = typeof item.path === 'string' ? item.path : (typeof value.path === 'string' ? value.path : '')
  const revVal = shortRev(item, value, coveredBy)
  const rev = revVal ? ` rev=${revVal}` : ''
  const sym = typeof item.symbol === 'string' ? `#${item.symbol}` : ''
  const lines = typeof item.startLine === 'number' && typeof item.endLine === 'number'
    ? ` L${item.startLine}-${item.endLine}` : ''
  const range = typeof item.offset === 'number' && typeof item.end === 'number' && typeof item.total === 'number' && !item.complete
    ? ` [${item.offset}:${item.end}/${item.total}]` : ''
  const covered = coveredBy && typeof coveredBy.startLine === 'number' && typeof coveredBy.endLine === 'number'
    && (coveredBy.startLine !== item.startLine || coveredBy.endLine !== item.endLine)
    ? ` (in L${coveredBy.startLine}-${coveredBy.endLine})` : ''
  const nextOff = item.nextOffset ?? value.nextOffset
  const nextCur = item.nextCursor ?? value.nextCursor
  const nextChar = item.nextCharOffset ?? value.nextCharOffset
  const extra = [
    nextOff != null ? `nextOffset=${nextOff}` : '',
    typeof nextCur === 'string' ? `nextCursor=${nextCur}` : '',
    nextChar != null ? `nextCharOffset=${nextChar}` : '',
  ].filter(Boolean).join(' ')
  return `${file}${sym}${lines}${range}${rev}${covered}${extra ? ' ' + extra : ''}`.trim()
}

function compactStub(item: Data, value: Data, entry: Entry, messageId: string, coveredBy?: StoredItem): string {
  return `[Unchanged read: ${itemSummary(item, value, coveredBy)}; full body already in call=${entry.callId} msg=${messageId}]`
}

function compact(value: Data, entry: Entry, messageId: string): string {
  const items = Array.isArray(value.items) ? value.items : []
  if (items.length === 1) return compactStub(data(items[0]) ?? {}, value, entry, messageId)
  if (items.length > 1) return items.map(row => compactStub(data(row) ?? {}, value, entry, messageId)).join('\n')
  return compactStub({}, value, entry, messageId)
}

function extractStoredItem(row: Data, value: Data): StoredItem | undefined {
  if (row.error || typeof row.path !== 'string' || typeof row.text !== 'string') return
  const rev = typeof row.revision === 'string' ? row.revision : (typeof value.revision === 'string' ? value.revision : undefined)
  if (!rev || !/^[a-f0-9]{64}$/i.test(rev)) return
  return {
    path: row.path,
    revision: rev.toLowerCase(),
    revHandle: typeof row.revHandle === 'string' ? row.revHandle : undefined,
    startLine: typeof row.startLine === 'number' ? row.startLine : undefined,
    endLine: typeof row.endLine === 'number' ? row.endLine : undefined,
    complete: typeof row.complete === 'boolean' ? row.complete : undefined,
    displayTruncated: Boolean(row.displayTruncated || value.displayTruncated),
    offset: typeof row.offset === 'number' ? row.offset : undefined,
    end: typeof row.end === 'number' ? row.end : undefined,
    total: typeof row.total === 'number' ? row.total : undefined,
    view: typeof row.view === 'string' ? row.view : undefined,
    format: typeof value.format === 'string' ? value.format : undefined,
    text: row.text,
  }
}

function isLineRangeComplete(item: { startLine?: number; endLine?: number; displayTruncated?: boolean; view?: string; format?: string; offset?: number; complete?: boolean }): boolean {
  if (item.displayTruncated || item.view !== undefined) return false
  if (item.format !== undefined && item.format !== 'text') return false
  if (item.offset !== undefined && (item.offset !== 0 || item.complete !== true)) return false
  return typeof item.startLine === 'number' && Number.isSafeInteger(item.startLine) && item.startLine >= 1
    && typeof item.endLine === 'number' && Number.isSafeInteger(item.endLine) && item.endLine >= item.startLine
}

function coversItem(prev: StoredItem, cur: StoredItem): boolean {
  if (prev.path !== cur.path || prev.revision !== cur.revision) return false
  if (prev.view !== cur.view || prev.format !== cur.format) return false
  if (prev.text === cur.text && prev.startLine === cur.startLine && prev.endLine === cur.endLine
    && prev.offset === cur.offset && prev.end === cur.end && prev.complete === cur.complete) return true
  if (!isLineRangeComplete(prev) || !isLineRangeComplete(cur)) return false
  if (prev.startLine! > cur.startLine! || cur.endLine! > prev.endLine!) return false
  const prevLines = prev.text.split('\n')
  const curLines = cur.text.split('\n')
  const relStart = cur.startLine! - prev.startLine!
  const expectedLen = cur.endLine! - cur.startLine! + 1
  if (curLines.length !== expectedLen || relStart + expectedLen > prevLines.length) return false
  for (let i = 0; i < expectedLen; i++) {
    if (prevLines[relStart + i] !== curLines[i]) return false
  }
  return true
}

function findCoveringProof(state: State, workspace: string, cur: StoredItem): { entry: Entry; messageId: string; prev: StoredItem } | undefined {
  for (const [entry, messageId] of state.proof) {
    if (entry.workspace !== workspace) continue
    for (const prev of entry.items) {
      if (coversItem(prev, cur)) return { entry, messageId, prev }
    }
  }
  return undefined
}

function parseBatchParts(body: string, items: Data[]): { head: string; parts: string[] } | undefined {
  if (!body.startsWith('[batch ')) return undefined
  const firstNl = body.indexOf('\n')
  if (firstNl < 0) return undefined
  const head = body.slice(0, firstNl)
  const rest = body.slice(firstNl + 1)
  const parts: string[] = []
  let pos = 0
  for (let i = 0; i < items.length; i++) {
    const r = items[i]!
    if (r.error || typeof r.path !== 'string' || typeof r.text !== 'string' || typeof r.revision !== 'string') return undefined
    const rawBlock = `${r.path} L${r.startLine}-${r.endLine} [${r.offset}:${r.end}/${r.total}]\n[revision=${r.revision}]\n${r.text}`
    let matched: string | undefined
    if (rest.startsWith(rawBlock, pos)) {
      matched = rawBlock
    } else {
      const labelPath = /[\r\n\t\x00-\x1f]/.test(r.path) ? JSON.stringify(r.path) : r.path
      const range = r.complete && !r.offset ? '' : ` [${r.offset}:${r.end}/${r.total}]`
      const revToken = typeof r.revHandle === 'string' && r.revHandle ? r.revHandle : r.revision
      const compactBlock = `${labelPath} L${r.startLine}-${r.endLine}${range} revision=${revToken}\n${r.text}`
      if (rest.startsWith(compactBlock, pos)) matched = compactBlock
    }
    if (matched === undefined) return undefined
    parts.push(matched)
    pos += matched.length
    if (i < items.length - 1) {
      if (rest[pos] !== '\n') return undefined
      pos++
    }
  }
  if (pos !== rest.length) return undefined
  return { head, parts }
}

function harmless(exec: Readonly<ToolExecution>): boolean {
  if (HARMLESS_TOOLS.has(exec.name)) return true
  const args = data(exec.arguments)
  return exec.name === 'forge_edit' && args?.dryRun === true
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
    const candidates = [...states.values()].filter(state => sessionIdOf(state.session) === options.sessionId)
    for (const state of candidates) invalidate(state)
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
          if (!query) return inherited
          const value = data(result.value), body = bodyOf(result.content)
          if (!value || !body || value.error || Number(value.failed ?? 0) !== 0
            || !isDirectReadValue(value)
            || typeof value.workspace !== 'string' || !value.workspace || !Array.isArray(value.items)
            || value.items.some(item => !data(item) || item.error)
            || !/^[a-f0-9]{64}$/i.test(String(value.revision ?? value.snapshot ?? ''))) return inherited
          if (bodyOf(tool.output.render(exec.arguments, result.value)) !== body
            || inherited !== undefined && bodyOf(inherited) !== body) return inherited
          const state = current(exec.agent as unknown as Agent)
          if (!state) return inherited
          const args = encoded(query)
          // 1. Exact whole-read match
          for (const [entry, messageId] of state.proof) {
            if (entry.args !== args || entry.workspace !== value.workspace || entry.body !== body) continue
            const short = compact(value, entry, messageId)
            if (Buffer.byteLength(short) < Buffer.byteLength(body)) return textContent(short)
          }
          // 2. Sub-range containment for single-item reads
          if (value.items.length === 1) {
            const row = data(value.items[0])
            const cur = row ? extractStoredItem(row, value) : undefined
            if (cur) {
              const hit = findCoveringProof(state, value.workspace, cur)
              if (hit) {
                const short = compactStub(row!, value, hit.entry, hit.messageId, hit.prev)
                if (Buffer.byteLength(short) < Buffer.byteLength(body)) return textContent(short)
              }
            }
          }
          // 3. Batch read per-item dedup
          let finalBody = body
          let storedItems: StoredItem[] | undefined
          if (value.items.length > 1 && body.startsWith('[batch ')) {
            const parsed = parseBatchParts(body, value.items as Data[])
            if (parsed) {
              let replacedAny = false
              const kept: StoredItem[] = []
              const rebuilt = parsed.parts.map((part, idx) => {
                const row = value.items[idx] as Data
                const cur = extractStoredItem(row, value)
                const hit = cur ? findCoveringProof(state, value.workspace, cur) : undefined
                if (hit) {
                  const stub = compactStub(row, value, hit.entry, hit.messageId, hit.prev)
                  if (Buffer.byteLength(stub) < Buffer.byteLength(part)) {
                    replacedAny = true
                    return stub
                  }
                }
                if (cur) kept.push(cur)
                return part
              })
              if (replacedAny) {
                const candidate = [parsed.head, ...rebuilt].join('\n')
                if (Buffer.byteLength(candidate) < Buffer.byteLength(body)) {
                  finalBody = candidate
                  storedItems = kept
                }
              }
            }
          }
          if (storedItems === undefined) {
            storedItems = []
            for (const rawItem of value.items) {
              const row = data(rawItem)
              const cur = row ? extractStoredItem(row, value) : undefined
              if (cur) storedItems.push(cur)
            }
          }
          const bytes = Buffer.byteLength(finalBody) + Buffer.byteLength(args) + Buffer.byteLength(value.workspace) + 512
          if (bytes <= MAX_BYTES) {
            state.entries.set(exec.token, {
              args, workspace: value.workspace, body: finalBody, callId: exec.callId,
              published: false, bytes, epoch: state.epoch, items: storedItems,
            })
            trim(state)
          }
          if (finalBody !== body) return textContent(finalBody)
        } catch { /* Missing or malformed host evidence preserves the full result. */ }
        return inherited
      } } as T
    },
    dispose() {
      stopped = true
      for (const off of disposers.splice(0)) off()
      states.clear()
    },
  }
}
