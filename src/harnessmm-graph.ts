/** Bounded, literal EDGs. No expression evaluation or runtime argument synthesis. */
import { createHash } from 'node:crypto'

export type Json = null | boolean | number | string | Json[] | { [key: string]: Json }
export type Scalar = null | boolean | number | string
export interface Check { path: (string | number)[]; equals: Scalar }
export interface Guard extends Check { node: string }
export interface Action { name: string; args: { [key: string]: Json } }
export interface Watch { path: string; sha256: string }
export interface Node {
  id: string
  after: string[]
  action: Action
  when: Guard[]
  accept: Check[]
  watches: Watch[]
}
export interface Graph {
  version: 1
  root: { action: Action; accept: Check[] }
  nodes: Node[]
}

export function canonical(value: unknown, depth = 0): string {
  if (depth > 40) throw new TypeError('JSON nesting exceeds 40')
  if (value === null || typeof value === 'boolean' || typeof value === 'string') return JSON.stringify(value)
  if (typeof value === 'number' && Number.isFinite(value)) return JSON.stringify(value)
  if (Array.isArray(value)) {
    if (Object.keys(value).length !== value.length) throw new TypeError('sparse or decorated array')
    return '[' + value.map(x => canonical(x, depth + 1)).join(',') + ']'
  }
  if (value && typeof value === 'object' && [Object.prototype, null].includes(Object.getPrototypeOf(value))) {
    return '{' + Object.keys(value).sort().map(key => JSON.stringify(key) + ':' + canonical((value as Record<string, unknown>)[key], depth + 1)).join(',') + '}'
  }
  throw new TypeError('expected lossless JSON')
}
export const hash = (value: unknown): string => createHash('sha256').update(canonical(value)).digest('hex')
export function frozen<T>(value: T): T {
  if (value && typeof value === 'object') { Object.values(value).forEach(frozen); Object.freeze(value) }
  return value
}
function object(value: unknown, fields: string[]): Record<string, unknown> {
  if (!value || typeof value !== 'object' || Array.isArray(value)) throw new TypeError('expected object')
  if (Object.keys(value).some(key => !fields.includes(key))) throw new TypeError('unknown field')
  return value as Record<string, unknown>
}
function checks(value: unknown, guard = false): void {
  if (!Array.isArray(value) || value.length < 1 || value.length > 16) throw new TypeError('expected 1..16 conditions')
  for (const entry of value) {
    const c = object(entry, guard ? ['node', 'path', 'equals'] : ['path', 'equals'])
    if (guard && typeof c.node !== 'string') throw new TypeError('guard requires node')
    if (!Array.isArray(c.path) || c.path.length < 1 || c.path.length > 16 || c.path.some(x =>
      !(typeof x === 'string' && x.length > 0 && !['__proto__', 'constructor', 'prototype'].includes(x)) &&
      !(typeof x === 'number' && Number.isSafeInteger(x) && x >= 0))) throw new TypeError('invalid condition path')
    if (!(c.equals === null || ['string', 'boolean'].includes(typeof c.equals) || typeof c.equals === 'number' && Number.isFinite(c.equals))) throw new TypeError('condition requires scalar equals')
  }
}
function action(value: unknown, available: Set<string>, mode: 'native' | 'ptc'): void {
  const a = object(value, ['name', 'args'])
  if (typeof a.name !== 'string' || !available.has(a.name) || (mode === 'ptc') !== (a.name === 'run_code')) throw new TypeError('action is outside the current executor surface')
  if (!a.args || typeof a.args !== 'object' || Array.isArray(a.args)) throw new TypeError('action args must be a literal object')
  canonical(a.args)
}

export function validateGraph(input: unknown, root: Action, available: Set<string>, mode: 'native' | 'ptc'): Readonly<Graph> {
  const raw = canonical(input)
  if (Buffer.byteLength(raw) > 65536) throw new TypeError('graph exceeds 64 KiB')
  const graph = JSON.parse(raw) as Graph
  object(graph, ['version', 'root', 'nodes'])
  if (graph.version !== 1 || !Array.isArray(graph.nodes) || graph.nodes.length < 1 || graph.nodes.length > 8) throw new TypeError('expected graph v1 with 1..8 nodes')
  object(graph.root, ['action', 'accept'])
  action(graph.root.action, available, mode)
  if (canonical(graph.root.action) !== canonical(root)) throw new TypeError('root differs from the authored current action')
  checks(graph.root.accept)
  const seen = new Set(['root'])
  for (const node of graph.nodes) {
    object(node, ['id', 'after', 'action', 'when', 'accept', 'watches'])
    if (typeof node.id !== 'string' || !/^[a-zA-Z][a-zA-Z0-9_-]{0,31}$/.test(node.id) || seen.has(node.id)) throw new TypeError('invalid or duplicate node id')
    if (!Array.isArray(node.after) || node.after.length < 1 || node.after.length > 8 || new Set(node.after).size !== node.after.length || node.after.some(id => !seen.has(id))) throw new TypeError('nodes must be topologically ordered and rooted')
    action(node.action, available, mode)
    checks(node.when, true)
    checks(node.accept)
    if (node.when.some(g => !node.after.includes(g.node))) throw new TypeError('guards must reference declared predecessors')
    if (!Array.isArray(node.watches) || node.watches.length > 8) throw new TypeError('expected at most 8 file watches')
    for (const watch of node.watches) {
      object(watch, ['path', 'sha256'])
      if (typeof watch.path !== 'string' || !watch.path || watch.path.includes('\0') || typeof watch.sha256 !== 'string' || !/^[a-f0-9]{64}$/.test(watch.sha256)) throw new TypeError('watch requires path and full SHA-256')
    }
    seen.add(node.id)
  }
  return frozen(graph)
}

/** Missing values never compare equal, including equals:null. Only own properties count. */
export function matches(value: unknown, condition: Check): boolean {
  for (const part of condition.path) {
    if (!value || typeof value !== 'object' || !Object.hasOwn(value, part)) return false
    value = (value as Record<string | number, unknown>)[part]
  }
  return value === condition.equals
}

export function parseEnvelope(text: string): unknown | undefined {
  const open = '<forge_edg>', close = '</forge_edg>'
  const start = text.indexOf(open)
  if (start < 0) return undefined
  const end = text.indexOf(close, start + open.length)
  if (end < 0 || text.indexOf(open, start + open.length) >= 0 || text.indexOf(close, end + close.length) >= 0) throw new TypeError('expected one complete EDG envelope')
  const raw = text.slice(start + open.length, end)
  if (Buffer.byteLength(raw) > 65536) throw new TypeError('graph exceeds 64 KiB')
  return JSON.parse(raw)
}
