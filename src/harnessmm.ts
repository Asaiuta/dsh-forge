/** Shared EDG/GDR/CCS controller, independent of the native/PTC tool dispatcher. */
import { randomUUID } from 'node:crypto'
import { canonical, frozen, hash, matches, validateGraph, type Action, type Graph, type Json, type Node, type Watch } from './harnessmm-graph.ts'

export interface Receipt { callId: string; action: Action; result: Json }
export interface Boundary {
  id: string
  requestHash: string
  surface: string
  mode: 'native' | 'ptc'
  available: Set<string>
  signal: AbortSignal
}
export interface Candidate { id: string; action: Action; predecessors: Receipt[] }
export type Selector = (candidates: readonly Candidate[], signal: AbortSignal) => Promise<string | null>
export type Audit = (event: Record<string, unknown>) => void
interface Pending { node: string; callId: string; boundary?: string; requestHash?: string; action: Action; dispatched?: boolean }
interface State {
  instance: string
  graph: Readonly<Graph>
  hash: string
  surface: string
  mode: 'native' | 'ptc'
  receipts: Map<string, Receipt>
  consumed: Set<string>
  pending?: Pending
}
export interface Selection { node: string; callId: string; action: Action }

export class HarnessController {
  private state?: State
  private selecting = false
  private generation = 0
  private auditFailed = false
  private dispatched = new Set<string>()
  constructor(private readonly audit: Audit, private readonly watch: (watch: Watch, signal: AbortSignal) => Promise<boolean>) {}

  /** Logging failures disable reuse, never turn a completed write into a retryable exception. */
  record(event: Record<string, unknown>): boolean {
    if (this.auditFailed) return false
    try { this.audit(frozen(JSON.parse(canonical(event)))); return true }
    catch { this.auditFailed = true; this.state = undefined; this.generation++; return false }
  }
  invalidate(reason: string): void {
    const prior = this.state
    this.state = undefined
    this.generation++
    if (prior) this.record({ type: 'invalidate', instance: prior.instance, graph: prior.hash, reason, pending: prior.pending ?? null })
  }
  confirmHistory(lastToolCallId: string | undefined): void {
    const latest = this.state ? [...this.state.receipts.values()].at(-1)?.callId : undefined
    if (this.state && latest !== lastToolCallId) this.invalidate('history-frontier-changed')
  }
  /** Recheck after host approval, immediately before the original dispatcher runs. */
  async beforeDispatch(callId: string, action: Action, signal: AbortSignal, environment?: () => Promise<boolean>): Promise<boolean> {
    const state = this.state, pending = state?.pending, generation = this.generation
    if (!state || !pending || pending.callId !== callId || !pending.boundary || this.dispatched.has(callId)
      || signal.aborted || canonical(pending.action) !== canonical(action)) return false
    this.dispatched.add(callId)
    const node = state.graph.nodes.find(n => n.id === pending.node)!
    try {
      for (const watch of node.watches) {
        const matched = await this.watch(watch, signal)
        if (signal.aborted || generation !== this.generation) return false
        if (!this.record({ type: 'watch', instance: state.instance, graph: state.hash, node: node.id, boundary: pending.boundary, phase: 'dispatch', watch, matched }) || !matched) {
          this.invalidate('snapshot-changed-before-dispatch'); return false
        }
      }
      if (environment) {
        const matched = await environment()
        if (signal.aborted || generation !== this.generation) return false
        if (!matched) { this.invalidate('environment-changed-before-dispatch'); return false }
      }
      if (signal.aborted || generation !== this.generation) return false
      if (!this.record({ type: 'dispatch', instance: state.instance, graph: state.hash, node: node.id, boundary: pending.boundary, requestHash: pending.requestHash, callId, action })) return false
      pending.dispatched = true
      return true
    } catch { this.invalidate('dispatch-watch-failed'); return false }
  }
  author(graph: unknown, rootCallId: string, root: Action, boundary: Boundary): boolean {
    this.invalidate('new-author')
    if (this.auditFailed || boundary.signal.aborted) return false
    try {
      const validated = validateGraph(graph, root, boundary.available, boundary.mode)
      const digest = hash(validated)
      if (!this.record({ type: 'author', instance: boundary.id, graph: validated, graphHash: digest, boundary: boundary.id, requestHash: boundary.requestHash, surface: boundary.surface, mode: boundary.mode, rootCallId })) return false
      this.state = { instance: boundary.id, graph: validated, hash: digest, surface: boundary.surface, mode: boundary.mode,
        receipts: new Map(), consumed: new Set(['root']), pending: { node: 'root', callId: rootCallId, action: validated.root.action } }
      return true
    } catch (error) { this.record({ type: 'author-rejected', reason: String(error) }); return false }
  }

  /** Feed only authoritative, settled outer tool receipts (never PTC child calls). */
  observe(receipt: Receipt): void {
    const state = this.state
    if (!state) return
    const pending = state.pending
    if (!pending || pending.callId !== receipt.callId) {
      const previous = [...state.receipts.values()].find(r => r.callId === receipt.callId)
      if (previous && canonical(previous) === canonical(receipt)) return
      this.invalidate('unexpected-or-conflicting-receipt'); return
    }
    if (canonical(pending.action) !== canonical(receipt.action)) { this.invalidate('executed-arguments-changed'); return }
    const bytes = canonical(receipt)
    if (Buffer.byteLength(bytes) > 262144) { this.invalidate('receipt-too-large'); return }
    const snapshot = frozen(JSON.parse(bytes)) as Receipt
    if (!this.record({ type: 'receipt', instance: state.instance, graph: state.hash, node: pending.node, receipt: snapshot, receiptHash: hash(snapshot) })) return
    if (pending.boundary && !pending.dispatched) { this.invalidate('continuation-not-dispatched'); return }
    if (pending.boundary && !this.record({ type: 'certificate', instance: state.instance, graph: state.hash, node: pending.node,
      callback: { id: pending.boundary, requestHash: pending.requestHash, forwarded: false }, action: snapshot.action, callId: snapshot.callId,
      predecessors: (state.graph.nodes.find(n => n.id === pending.node)?.after ?? []).map(id => ({ node: id, receiptHash: hash(state.receipts.get(id)) })),
      receiptHash: hash(snapshot), mode: state.mode, scope: 'outer-tool-call' })) return
    state.pending = undefined
    state.receipts.set(pending.node, snapshot)
    const contract = pending.node === 'root' ? state.graph.root : state.graph.nodes.find(n => n.id === pending.node)!
    const result = snapshot.result as Record<string, Json>
    if (result.isError !== false || !contract.accept.every(c => matches(result, c))) this.invalidate('result-not-accepted')
  }

  async choose(boundary: Boundary, select?: Selector): Promise<Selection | undefined> {
    if (this.selecting) { this.invalidate('overlapping-callback'); return }
    const state = this.state
    if (!state || this.auditFailed) return
    if (boundary.signal.aborted || state.pending || state.surface !== boundary.surface || state.mode !== boundary.mode) {
      this.invalidate('cancelled-pending-or-surface-changed'); return
    }
    this.selecting = true
    const generation = this.generation
    try {
      const ready: Node[] = []
      for (const node of state.graph.nodes) {
        if (state.consumed.has(node.id) || !node.after.every(id => state.receipts.has(id))) continue
        if (!boundary.available.has(node.action.name) || !node.when.every(c => matches(state.receipts.get(c.node)?.result, c))) continue
        ready.push(node)
      }
      if (ready.length === 0) { this.invalidate('no-eligible-node'); return }
      const candidates = frozen(ready.map(node => ({ id: node.id, action: node.action, predecessors: node.after.map(id => state.receipts.get(id)!) })))
      const id = ready.length === 1 ? ready[0]!.id : await select?.(candidates, boundary.signal)
      if (this.generation !== generation || boundary.signal.aborted) return
      const node = ready.find(n => n.id === id)
      if (!node) { this.invalidate('selector-abstained-or-invalid'); return }
      for (const watch of node.watches) {
        const matched = await this.watch(watch, boundary.signal)
        if (this.generation !== generation || boundary.signal.aborted) return
        if (!this.record({ type: 'watch', instance: state.instance, graph: state.hash, node: node.id, boundary: boundary.id, phase: 'selection', watch, matched })) return
        if (!matched) { this.invalidate('snapshot-changed-or-unavailable'); return }
      }
      if (this.generation !== generation || boundary.signal.aborted) return
      const pending = { node: node.id, callId: `forge-edg-${randomUUID()}`, boundary: boundary.id, requestHash: boundary.requestHash, action: node.action }
      if (!this.record({ type: 'substitute', instance: state.instance, graph: state.hash, ...pending, candidates: ready.map(n => n.id), selector: ready.length === 1 ? 'unique' : 'typed', scope: 'outer-tool-call' })) return
      // Reserve before exposing the action; interrupted streams can never replay it.
      state.consumed.add(node.id)
      state.pending = pending
      return { node: node.id, callId: pending.callId, action: node.action }
    } catch (error) { this.invalidate('selection-or-watch-failed'); this.record({ type: 'controller-error', reason: String(error) }); return }
    finally { this.selecting = false }
  }
}

export { verifyCertificates, verifyAudit } from './harnessmm-audit.ts'
