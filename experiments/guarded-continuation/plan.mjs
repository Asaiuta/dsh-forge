import { createHash } from 'node:crypto'

const plain = value => value !== null && typeof value === 'object' && !Array.isArray(value) && Object.getPrototypeOf(value) === Object.prototype
const keys = (value, allowed) => plain(value) && Object.keys(value).every(key => allowed.includes(key))
const field = value => Array.isArray(value) && value.length > 0 && value.length <= 8 && value.every(key => typeof key === 'string' && /^[A-Za-z0-9_]+$/.test(key) && !['__proto__', 'constructor', 'prototype'].includes(key))
const scalar = value => value === null || typeof value === 'string' || typeof value === 'boolean' || (typeof value === 'number' && Number.isFinite(value))

/** Reject lossy/non-JSON inputs before any tool is dispatched. */
function assertJson(value, depth = 0) {
  if (depth > 24) throw new Error('plan JSON exceeds depth limit')
  if (scalar(value)) return
  if (!Array.isArray(value) && !plain(value)) throw new Error('plan requires plain lossless JSON')
  if (Array.isArray(value) && Object.keys(value).length !== value.length) throw new Error('sparse arrays are not supported')
  for (const child of Object.values(value)) assertJson(child, depth + 1)
}

export function validatePlan(input) {
  assertJson(input)
  if (!keys(input, ['nodes']) || !Array.isArray(input.nodes) || input.nodes.length < 1 || input.nodes.length > 8) throw new Error('plan needs 1–8 nodes')
  const seen = new Set()
  for (const node of input.nodes) {
    if (!keys(node, ['id', 'tool', 'args', 'accept', 'watch']) || typeof node.id !== 'string' || !/^[a-z][a-z0-9_]{0,31}$/.test(node.id) || seen.has(node.id)) throw new Error('node ids must be unique identifiers')
    if (typeof node.tool !== 'string' || !/^[A-Za-z][A-Za-z0-9_-]{0,79}$/.test(node.tool) || ['run_code', 'constructor', 'prototype'].includes(node.tool) || !plain(node.args)) throw new Error('invalid literal tool call')
    if (!keys(node.accept, ['field', 'equals']) || !field(node.accept.field) || !Object.hasOwn(node.accept, 'equals') || !scalar(node.accept.equals)) throw new Error('each node needs a scalar equality guard')
    if (node.watch !== undefined) {
      if (!Array.isArray(node.watch) || node.watch.length > 8) throw new Error('watch permits at most 8 files')
      for (const watch of node.watch) {
        if (!keys(watch, ['path', 'from', 'field', 'sha256']) || typeof watch.path !== 'string' || !watch.path.trim() || watch.path.length > 2048) throw new Error('invalid watched path')
        if (Object.hasOwn(watch, 'sha256')) {
          if (typeof watch.sha256 !== 'string' || !/^[a-f0-9]{64}$/.test(watch.sha256) || 'from' in watch || 'field' in watch) throw new Error('watch needs one full literal SHA-256 or one earlier receipt reference')
        } else if (!seen.has(watch.from) || !field(watch.field)) throw new Error('watch must reference an earlier receipt field')
      }
    }
    seen.add(node.id)
  }
  const encoded = JSON.stringify(input)
  if (Buffer.byteLength(encoded) > 65536) throw new Error('plan exceeds 64 KiB')
  return JSON.parse(encoded)
}

/** Self-contained: this exact function is serialized into the native PTC program. */
async function runPlan(plan, tools) {
  const receipts = [], values = Object.create(null)
  const at = (value, path) => path.reduce((v, key) => v !== null && typeof v === 'object' && Object.hasOwn(v, key) ? v[key] : undefined, value)
  for (const node of plan.nodes) {
    try {
      for (const watch of node.watch ?? []) {
        const expected = watch.sha256 ?? at(values[watch.from], watch.field)
        if (typeof expected !== 'string' || !/^[a-f0-9]{64}$/.test(expected)) return { status: 'deferred', at: node.id, reason: 'missing_snapshot', receipts }
        const value = await tools.ff_file({ action: 'read', files: [{ path: watch.path, startLine: 1, endLine: 1 }] })
        receipts.push({ node: node.id, kind: 'watch', path: watch.path, value })
        const read = value?.read
        if (read?.complete !== true || read.total !== 1 || read.items?.length !== 1 || read.items[0].snapshot !== expected) return { status: 'deferred', at: node.id, reason: 'source_changed_or_unreadable', receipts }
      }
      const value = await tools[node.tool](node.args)
      values[node.id] = value
      receipts.push({ node: node.id, kind: 'action', value })
      if (at(value, node.accept.field) !== node.accept.equals) return { status: 'deferred', at: node.id, reason: 'guard_rejected', receipts }
    } catch (error) {
      return { status: 'deferred', at: node.id, reason: 'tool_error', error: String(error?.message ?? error), receipts }
    }
  }
  return { status: 'completed', receipts }
}

/** Compile fixed arguments, never tool-generated strings, into one function-body PTC call. */
export function compilePlan(input) {
  const plan = validatePlan(input)
  const encoded = JSON.stringify(plan)
  const planHash = createHash('sha256').update(encoded).digest('hex')
  const code = `const plan = JSON.parse(${JSON.stringify(encoded)});\nconst result = await (${runPlan.toString()})(plan, tools);\nreturn {planHash:${JSON.stringify(planHash)},...result};`
  return { planHash, plan, call: { code, description: 'Run a fixed Forge continuation; stop at an unsupported receipt' } }
}
