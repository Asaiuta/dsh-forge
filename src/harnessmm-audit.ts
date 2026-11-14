/** Offline causal verification. Audit claims alone are not provider billing evidence. */
import { canonical, hash, matches, validateGraph, type Graph, type Node, type Watch } from './harnessmm-graph.ts'
import type { Receipt } from './harnessmm.ts'

type Event = Record<string, unknown>
export interface RequestRecord { role: string; requestHash: string }
interface Pending {
  node: string; callId: string; boundary?: string; requestHash?: string
  dispatched: boolean; receipt?: Receipt
}
interface Instance {
  id: string; digest: string; graph: Readonly<Graph>; mode: string
  receipts: Map<string, Receipt>; consumed: Set<string>; pending?: Pending; failed: boolean
  watches: Map<string, Watch[]>
}
const same = (a: unknown, b: unknown): boolean => canonical(a) === canonical(b)
function requireThat(value: unknown, reason: string): asserts value {
  if (!value) throw new Error(`invalid HarnessMM evidence: ${reason}`)
}
function identifier(value: unknown): string {
  requireThat(typeof value === 'string' && value.length > 0, 'missing identity')
  return value
}
function digest(value: unknown): string {
  requireThat(typeof value === 'string' && /^[a-f0-9]{64}$/.test(value), 'missing request fingerprint')
  return value
}
function accepted(state: Instance, id: string, receipt: Receipt): boolean {
  const contract = id === 'root' ? state.graph.root : state.graph.nodes.find(n => n.id === id)!
  return matches(receipt.result, { path: ['isError'], equals: false }) && contract.accept.every(c => matches(receipt.result, c))
}
function ready(state: Instance, node: Node): boolean {
  return !state.failed && !state.consumed.has(node.id) && node.after.every(id => {
    const prior = state.receipts.get(id)
    return prior && accepted(state, id, prior)
  }) && node.when.every(c => matches(state.receipts.get(c.node)?.result, c))
}
const watchKey = (node: string, boundary: string, phase: string): string => canonical([node, boundary, phase])
function checked(state: Instance, node: Node, boundary: string, phase: string): boolean {
  return same(state.watches.get(watchKey(node.id, boundary, phase)) ?? [], node.watches)
}
function settle(state: Instance, pending: Pending): void {
  state.receipts.set(pending.node, pending.receipt!)
  state.pending = undefined
  state.failed = !accepted(state, pending.node, pending.receipt!)
}

/** requests, when supplied, must be an independently captured complete ledger for this turn. */
export function verifyCertificates(events: Event[], requests?: readonly RequestRecord[]): number {
  const slow = new Map<string, unknown>(), seenSlow = new Set<string>()
  for (const event of events) if (event.type === 'slow-start') {
    const boundary = identifier(event.boundary)
    requireThat(!slow.has(boundary), 'duplicate slow callback')
    slow.set(boundary, event.requestHash)
  }
  const instances = new Set<string>(), calls = new Set<string>(), callbacks = new Set<string>()
  const substitutions: string[] = []
  let state: Instance | undefined, certificates = 0, closed = false
  for (const event of events) {
    requireThat(!closed, 'events after close')
    if (event.type === 'slow-start') {
      requireThat(!state, 'slow callback before graph invalidation')
      seenSlow.add(identifier(event.boundary))
      continue
    }
    if (event.type === 'close') {
      requireThat(!state, 'close without graph invalidation')
      closed = true
      continue
    }
    if (event.type === 'author') {
      const id = identifier(event.instance), boundary = identifier(event.boundary), callId = identifier(event.rootCallId)
      requireThat(!state && !instances.has(id) && !calls.has(callId) && id === boundary, 'duplicate or overlapping graph instance')
      requireThat(seenSlow.has(boundary) && digest(event.requestHash) === slow.get(boundary), 'author callback binding')
      requireThat(event.mode === 'native' || event.mode === 'ptc', 'executor mode')
      const raw = event.graph as Graph
      const available = new Set([raw.root.action.name, ...raw.nodes.map(n => n.action.name)])
      const graph = validateGraph(raw, raw.root.action, available, event.mode)
      requireThat(hash(graph) === event.graphHash, 'graph hash mismatch')
      state = { id, digest: hash(graph), graph, mode: event.mode, receipts: new Map(), consumed: new Set(['root']),
        pending: { node: 'root', callId, dispatched: false }, failed: false, watches: new Map() }
      instances.add(id); calls.add(callId)
      continue
    }
    if (!['invalidate', 'watch', 'substitute', 'dispatch', 'receipt', 'certificate'].includes(String(event.type))) continue
    requireThat(state && state.id === event.instance && state.digest === event.graph, 'inactive or different graph instance')
    if (event.type === 'invalidate') { state = undefined; continue }
    requireThat(!state.failed, 'execution after rejected result or watch')
    const node = state.graph.nodes.find(n => n.id === event.node)
    if (event.type === 'watch') {
      const boundary = identifier(event.boundary)
      requireThat(node && (event.phase === 'selection' || event.phase === 'dispatch'), 'watch phase/node')
      if (event.phase === 'selection') requireThat(!state.pending && ready(state, node) && !callbacks.has(boundary), 'selection watch order')
      else requireThat(state.pending?.node === node.id && state.pending.boundary === boundary && !state.pending.dispatched && !state.pending.receipt, 'dispatch watch order')
      const key = watchKey(node.id, boundary, event.phase), watched = state.watches.get(key) ?? []
      requireThat(watched.length < node.watches.length && same(node.watches[watched.length], event.watch), 'unexpected or duplicate watch')
      requireThat(typeof event.matched === 'boolean', 'watch result')
      if (!event.matched) state.failed = true
      else { watched.push(event.watch as Watch); state.watches.set(key, watched) }
      continue
    }
    if (event.type === 'substitute') {
      const boundary = identifier(event.boundary), callId = identifier(event.callId), requestHash = digest(event.requestHash)
      requireThat(node && !state.pending && ready(state, node), 'substitution before eligible predecessors')
      requireThat(!calls.has(callId) && !callbacks.has(boundary) && !slow.has(boundary), 'duplicate or forwarded substitution')
      const eligible = state.graph.nodes.filter(n => ready(state!, n)).map(n => n.id)
      requireThat(same(eligible, event.candidates) && event.selector === (eligible.length === 1 ? 'unique' : 'typed'), 'eligible candidates differ')
      requireThat(event.scope === 'outer-tool-call' && same(event.action, node.action) && checked(state, node, boundary, 'selection'), 'action or selection watch binding')
      state.pending = { node: node.id, callId, boundary, requestHash, dispatched: false }
      state.consumed.add(node.id); calls.add(callId); callbacks.add(boundary); substitutions.push(requestHash)
      continue
    }
    const pending = state.pending
    requireThat(pending && pending.node === event.node, 'missing pending action')
    const action = pending.node === 'root' ? state.graph.root.action : node!.action
    if (event.type === 'dispatch') {
      requireThat(node && pending.boundary && !pending.dispatched && !pending.receipt, 'missing substitution or duplicate dispatch')
      requireThat(event.callId === pending.callId && event.boundary === pending.boundary && event.requestHash === pending.requestHash
        && same(event.action, action) && checked(state, node, pending.boundary, 'dispatch'), 'dispatch binding or missing dispatch watch')
      pending.dispatched = true
      continue
    }
    if (event.type === 'receipt') {
      const receipt = event.receipt as Receipt
      requireThat(!pending.receipt && hash(receipt) === event.receiptHash && receipt.callId === pending.callId && same(receipt.action, action), 'receipt binding')
      pending.receipt = receipt
      if (pending.node === 'root') settle(state, pending)
      else if (!pending.dispatched) state.failed = true // Denials may settle, but cannot certify or unlock successors.
      continue
    }
    const callback = event.callback as { id: string; requestHash: string; forwarded: boolean } | undefined
    requireThat(node && pending.dispatched && pending.receipt && callback && callback.forwarded === false
      && callback.id === pending.boundary && callback.requestHash === pending.requestHash && !slow.has(callback.id)
      && event.callId === pending.callId && same(event.action, action) && event.receiptHash === hash(pending.receipt)
      && event.mode === state.mode && event.scope === 'outer-tool-call', 'certificate callback/dispatch/receipt binding')
    const predecessors = node.after.map(id => ({ node: id, receiptHash: hash(state!.receipts.get(id)) }))
    requireThat(same(event.predecessors, predecessors), 'predecessors belong to another instance or differ')
    settle(state, pending)
    certificates++
  }
  if (requests !== undefined) {
    const observed = requests.map(r => ({ role: identifier(r.role), requestHash: digest(r.requestHash) }))
    requireThat(substitutions.every(value => !observed.some(r => r.requestHash === value)), 'substituted request reached adapter')
    const expected = [...slow.values()].map(digest).sort()
    requireThat(same(expected, observed.filter(r => r.role === 'slow').map(r => r.requestHash).sort()), 'slow callback ledger differs')
  }
  return certificates
}

/** A hash chain detects internal edits/gaps; it is not an externally signed attestation. */
export function verifyAudit(rows: Event[], requests?: readonly RequestRecord[]): { certificates: number; closed: boolean; events: Event[] } {
  let previous: unknown = null
  const events: Event[] = []
  for (const [index, row] of rows.entries()) {
    const { hash: value, ...payload } = row
    requireThat(row.version === 1 && row.sequence === index + 1 && row.previous === previous && hash(payload) === value
      && row.session === rows[0]?.session && row.turn === rows[0]?.turn, 'audit hash chain')
    requireThat(row.event && typeof row.event === 'object' && !Array.isArray(row.event), 'audit event')
    previous = value
    events.push(row.event as Event)
  }
  return { certificates: verifyCertificates(events, requests), closed: events.at(-1)?.type === 'close', events }
}
